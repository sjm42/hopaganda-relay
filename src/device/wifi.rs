// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    eventloop::EspSystemEventLoop,
    hal::modem::Modem,
    handle::RawHandle,
    ipv4,
    netif::{EspNetif, NetifConfiguration},
    sntp::{EspSntp, SntpConf},
    wifi::{AccessPointConfiguration, AuthMethod, ClientConfiguration, Configuration, EspWifi, WifiDriver},
};
use settings::Profile;
use std::{
    ffi::CString,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

const AP_PASSWORD_LEN: usize = 8; // Minimum WPA2-Personal passphrase length.

impl Device {
    pub(super) fn print_setup(&self) {
        if let Some((name, password)) = self.status.ap.get() {
            println!("Setup only: {name} {password} http://10.42.42.1/");
        }
    }
}

pub(super) fn start(modem: Modem<'static>, d: Arc<Device>) -> anyhow::Result<thread::JoinHandle<()>> {
    let driver = WifiDriver::new(modem, EspSystemEventLoop::take()?, None)?;
    let ap = EspNetif::new_with_conf(&NetifConfiguration {
        ip_configuration: Some(ipv4::Configuration::Router(ipv4::RouterConfiguration {
            subnet: ipv4::Subnet {
                gateway: Ipv4Addr::new(10, 42, 42, 1),
                mask: ipv4::Mask(24),
            },
            dhcp_enabled: true,
            dns: None,
            secondary_dns: None,
        })),
        ..NetifConfiguration::wifi_default_router()
    })?;
    let station = EspNetif::new_with_conf(&NetifConfiguration::wifi_default_client())?;
    let mut wifi = EspWifi::wrap_all(driver, station, ap)?;
    wifi.set_configuration(&Configuration::Client(ClientConfiguration::default()))?;
    wifi.start()?;
    // Generate the per-boot password while radio entropy is available.
    let alphabet = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let password: String = (0..AP_PASSWORD_LEN)
        .map(|_| alphabet[(unsafe { sys::esp_random() } % 32) as usize] as char)
        .collect();
    let name = format!("Hopaganda-{}", &d.id[6..]);
    let ap = Configuration::AccessPoint(AccessPointConfiguration {
        ssid: name.as_str().try_into().map_err(|_| anyhow::anyhow!("AP name"))?,
        password: password
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("AP password"))?,
        auth_method: AuthMethod::WPA2Personal,
        max_connections: 2,
        channel: 1,
        ..Default::default()
    });
    let _ = d.status.ap.set((name, password));
    wifi.stop()?;
    Ok(thread::Builder::new()
        .name("profiles".into())
        .stack_size(24576)
        .spawn(move || profiles(wifi, ap, &d))?)
}

fn profiles(mut wifi: EspWifi<'_>, ap: Configuration, d: &Arc<Device>) {
    let (profiles, mut host, ntp) = d.with(|r| {
        let s = &r.state.settings;
        (s.profiles.clone(), s.hostname.clone(), s.ntp.clone())
    });
    if host.is_empty() {
        host = format!("hg-relay-{}", &d.id[6..]);
    }
    let mut time_config = SntpConf::default();
    if !ntp.is_empty() {
        time_config.servers.fill("");
        time_config.servers[0] = &ntp;
    }
    let s = &d.status;
    let mut index = 0;
    let mut alternate = false;
    loop {
        if d.request_ap.swap(false, Relaxed) || profiles.is_empty() {
            if wifi.set_configuration(&ap).and_then(|_| wifi.start()).is_ok() {
                d.last_activity.store(seconds() as u32, Relaxed);
                s.recovery.store(true, Relaxed);
                s.started.store(true, Relaxed);
                if !s.oled.load(Relaxed) {
                    d.print_setup();
                }
                // A configured relay leaves after 15 minutes without a page request, or when USER is held again.
                while profiles.is_empty()
                    || ((seconds() as u32).saturating_sub(d.last_activity.load(Relaxed)) < 900
                        && !d.request_ap.swap(false, Relaxed))
                {
                    wait(500);
                }
                s.recovery.store(false, Relaxed);
            } else {
                wait(3000);
            }
            let _ = wifi.stop();
            continue;
        }
        let profile = &profiles[index];
        index = (index + 1) % profiles.len();
        if let Ok(netif) = station(profile, &host, alternate)
            && wifi.swap_netif_sta(netif).is_ok()
        {
            alternate = !alternate;
            if let Ok(_credentials) = connect(&mut wifi, profile) {
                s.started.store(true, Relaxed);
                let start = seconds();
                let mut joined = false;
                let mut clock = None;
                let mut power = 0;
                while !d.request_ap.load(Relaxed) && (s.connected.load(Relaxed) || seconds() - start < 18) {
                    if wifi.driver().is_sta_connected().unwrap_or(false) {
                        if !joined {
                            joined = true;
                            unsafe { sys::esp_netif_create_ip6_linklocal(wifi.sta_netif().handle()) };
                        }
                        if let Ok(ap) = wifi.get_ap_info() {
                            let rssi = ap.signal_strength.into();
                            s.rssi.store(rssi, Relaxed);
                            let wanted = wifi_power(rssi, power);
                            if wanted != power && unsafe { sys::esp_wifi_set_max_tx_power(wanted) } == sys::ESP_OK {
                                power = wanted;
                                println!("Wi-Fi at {rssi} dBm, sending at {} dBm", power / 4);
                            }
                        }
                        let address = address(wifi.sta_netif());
                        if address.is_some() && !s.connected.load(Relaxed) && clock.is_none() {
                            // Start once DNS and routing are available. The service retries in the background.
                            let device = d.clone();
                            let synced = move |_| device.status.ntp_at.store(seconds().max(1) as u32, Relaxed);
                            match EspSntp::new_with_callback(&time_config, synced) {
                                Ok(sntp) => clock = Some(sntp),
                                Err(error) => eprintln!("Could not start SNTP: {error}"),
                            }
                        }
                        if let Ok(mut ip) = s.address.lock() {
                            *ip = address;
                        }
                        s.connected.store(address.is_some(), Relaxed);
                    } else if joined {
                        break;
                    }
                    wait(300);
                }
                drop(clock);
                let _ = wifi.disconnect();
                let _ = wifi.stop();
            }
        }
        s.connected.store(false, Relaxed);
        if let Ok(mut ip) = s.address.lock() {
            *ip = None;
        }
        let _ = wifi.stop();
        wait(600);
    }
}

fn station(p: &Profile, host: &str, alternate: bool) -> anyhow::Result<EspNetif> {
    let conf = if p.address.is_empty() {
        ipv4::ClientConfiguration::DHCP(ipv4::DHCPClientSettings {
            hostname: Some(host.try_into().map_err(|_| anyhow::anyhow!("hostname"))?),
        })
    } else {
        ipv4::ClientConfiguration::Fixed(ipv4::ClientSettings {
            ip: p.address.parse()?,
            subnet: ipv4::Subnet {
                gateway: p.gateway.parse()?,
                mask: ipv4::Mask(u32::from(p.mask.parse::<Ipv4Addr>()?).leading_ones() as u8),
            },
            dns: Some(p.dns.parse()?),
            secondary_dns: None,
        })
    };
    // Two distinct names allow the replacement interface to exist before the old one drops.
    let key = if alternate { "HG_STA_B" } else { "HG_STA_A" };
    Ok(EspNetif::new_with_conf(&NetifConfiguration {
        key: key.try_into().map_err(|_| anyhow::anyhow!("station key"))?,
        ip_configuration: Some(ipv4::Configuration::Client(conf)),
        ..NetifConfiguration::wifi_default_client()
    })?)
}

fn address(station: &EspNetif) -> Option<IpAddr> {
    if let Ok(info) = station.get_ip_info()
        && !info.ip.is_unspecified()
    {
        return Some(info.ip.into());
    }
    let mut ip = sys::esp_ip6_addr_t::default();
    if unsafe { sys::esp_netif_get_ip6_global(station.handle(), &mut ip) } != sys::ESP_OK {
        return None;
    }
    let mut bytes = [0; 16];
    for (out, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(ip.addr) {
        *out = word.to_ne_bytes();
    }
    Some(Ipv6Addr::from(bytes).into())
}

fn connect(wifi: &mut EspWifi<'_>, p: &Profile) -> anyhow::Result<Option<(CString, CString)>> {
    let mut config = ClientConfiguration {
        ssid: p.ssid.as_str().try_into().map_err(|_| anyhow::anyhow!("SSID"))?,
        auth_method: AuthMethod::WPA2Personal,
        ..Default::default()
    };
    // EspWifi selects the authentication mode. IDF's EAP extensions supply server verification.
    unsafe {
        sys::esp_wifi_sta_enterprise_disable();
        sys::esp_eap_client_clear_ca_cert();
    }
    let credentials = if p.username.is_empty() {
        config.password = p
            .password
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("passphrase"))?;
        None
    } else {
        config.auth_method = AuthMethod::WPA2Enterprise;
        let identity = if p.identity.is_empty() {
            &p.username
        } else {
            &p.identity
        };
        let ca = CString::new(p.ca.as_str())?;
        let domain = CString::new(p.server_domain.as_str())?;
        unsafe {
            sys::esp!(sys::esp_eap_client_set_identity(
                identity.as_ptr(),
                identity.len() as i32
            ))?;
            sys::esp!(sys::esp_eap_client_set_username(
                p.username.as_ptr(),
                p.username.len() as i32
            ))?;
            sys::esp!(sys::esp_eap_client_set_password(
                p.password.as_ptr(),
                p.password.len() as i32
            ))?;
            sys::esp!(sys::esp_eap_client_set_ca_cert(
                ca.as_ptr().cast(),
                ca.as_bytes_with_nul().len() as i32
            ))?;
            sys::esp!(sys::esp_eap_client_set_domain_name(domain.as_ptr()))?;
            sys::esp!(sys::esp_wifi_sta_enterprise_enable())?;
        }
        Some((ca, domain))
    };
    wifi.set_configuration(&Configuration::Client(config))?;
    wifi.start()?;
    wifi.connect()?;
    Ok(credentials)
}
