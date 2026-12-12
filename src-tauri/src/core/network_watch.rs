//! Watches local IPv6 readiness and notifies the frontend as soon as it changes.
//!
//! A network handover can leave the machine with an IPv6 address that is still
//! tentative or deprecated. IPv6-only proxy nodes cannot be dialled during that
//! window, which looks like a latency-test timeout. Windows tells us when an
//! address appears or its DAD state changes, so the UI can re-test immediately
//! instead of waiting for the next url-test interval.

use std::sync::atomic::{AtomicBool, Ordering};

use clash_verge_logging::{Type, logging};

static STARTED: AtomicBool = AtomicBool::new(false);
static IPV6_READY: AtomicBool = AtomicBool::new(false);

/// Start watching IPv6 address state. Idempotent.
pub fn start() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }

    let initial = detect_ipv6_ready();
    IPV6_READY.store(initial, Ordering::Release);
    logging!(info, Type::Network, "Local IPv6 ready at startup: {initial}");

    #[cfg(windows)]
    start_windows_watcher();
    #[cfg(not(windows))]
    start_polling_watcher();
}

/// Whether a preferred, globally routable IPv6 address currently exists.
pub fn is_ipv6_ready() -> bool {
    IPV6_READY.load(Ordering::Acquire)
}

const fn is_global_ipv6(addr: std::net::Ipv6Addr) -> bool {
    !addr.is_unspecified()
        && !addr.is_loopback()
        && !addr.is_multicast()
        && !addr.is_unicast_link_local()
        && !addr.is_unique_local()
        && addr.to_ipv4_mapped().is_none()
}

/// Emit only when the boolean changes. Used by the polling fallback.
#[cfg(not(windows))]
fn publish_change(ready: bool) {
    if IPV6_READY.swap(ready, Ordering::AcqRel) == ready {
        return;
    }

    logging!(info, Type::Network, "Local IPv6 readiness changed: {ready}");
    crate::core::handle::Handle::notify_network_changed(ready);
    if ready {
        ensure_tun_ipv6();
    }
}

/// Emit on every address change while IPv6 is usable. Switching between two
/// IPv6-capable networks keeps the boolean true but still breaks live sockets,
/// so the frontend needs another chance to re-test.
#[cfg(windows)]
fn publish_address_change(ready: bool) {
    let previous = IPV6_READY.swap(ready, Ordering::AcqRel);
    if !ready && !previous {
        return;
    }

    logging!(info, Type::Network, "Local IPv6 address changed (ready={ready})");
    crate::core::handle::Handle::notify_network_changed(ready);
    if ready {
        ensure_tun_ipv6();
    }
}

/// mihomo clears `tun.inet6-address` at config-load time when the OS has no
/// global IPv6 yet (`parseIPV6` + `verifyIP6`). Once IPv6 is ready, a TUN-only
/// `PATCH /configs` re-creates the TUN with IPv6 and adds its routes, without
/// restarting the core or dropping proxy connections.
fn ensure_tun_ipv6() {
    crate::process::AsyncHandler::spawn(|| async {
        if !crate::config::Config::verge()
            .await
            .latest_arc()
            .enable_tun_mode
            .unwrap_or(false)
        {
            return;
        }

        let inet6 = {
            let runtime = crate::config::Config::runtime().await.latest_arc();
            runtime
                .config
                .as_ref()
                .and_then(|config| config.get("tun"))
                .and_then(serde_yaml_ng::Value::as_mapping)
                .and_then(|tun| tun.get("inet6-address"))
                .and_then(|value| serde_json::to_value(value).ok())
                .filter(|value| !matches!(value, serde_json::Value::Array(items) if items.is_empty()))
                .unwrap_or_else(|| serde_json::json!(["fdfe:dcba:9876::1/126"]))
        };

        let patch = serde_json::json!({
            "tun": {
                "enable": true,
                "inet6-address": inet6,
            }
        });

        for attempt in 0..3 {
            let result = {
                let mihomo = crate::core::handle::Handle::mihomo().await;
                mihomo.patch_base_config(&patch).await
            };
            match result {
                Ok(()) => {
                    logging!(info, Type::Network, "TUN IPv6 applied after network change");
                    return;
                }
                Err(error) => {
                    logging!(
                        warn,
                        Type::Network,
                        "Failed to apply TUN IPv6 (attempt {}): {error}",
                        attempt + 1
                    );
                }
            }

            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
}

#[cfg(windows)]
fn detect_ipv6_ready() -> bool {
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetUnicastIpAddressTable, MIB_UNICASTIPADDRESS_TABLE,
    };
    use windows::Win32::Networking::WinSock::{AF_INET6, NldsPreferred};

    let mut table: *mut MIB_UNICASTIPADDRESS_TABLE = std::ptr::null_mut();
    let result = unsafe { GetUnicastIpAddressTable(AF_INET6, &mut table) };
    if result.0 != 0 || table.is_null() {
        return false;
    }

    let ready = unsafe {
        let entries = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), entries);
        rows.iter().any(|row| {
            if row.DadState != NldsPreferred {
                return false;
            }

            let bytes = row.Address.Ipv6.sin6_addr.u.Byte;
            is_global_ipv6(std::net::Ipv6Addr::from(bytes))
        })
    };

    unsafe { FreeMibTable(table as *const core::ffi::c_void) };
    ready
}

#[cfg(not(windows))]
fn detect_ipv6_ready() -> bool {
    use network_interface::{NetworkInterface, NetworkInterfaceConfig as _};

    NetworkInterface::show()
        .map(|interfaces| {
            interfaces
                .iter()
                .flat_map(|interface| interface.addr.iter())
                .any(|addr| match addr.ip() {
                    std::net::IpAddr::V6(addr) => is_global_ipv6(addr),
                    std::net::IpAddr::V4(_) => false,
                })
        })
        .unwrap_or(false)
}

#[cfg(windows)]
fn start_windows_watcher() {
    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::IpHelper::NotifyUnicastIpAddressChange;
    use windows::Win32::Networking::WinSock::AF_INET6;

    let (tx, rx) = mpsc::channel::<()>();
    let context = Box::into_raw(Box::new(tx));
    let mut handle = HANDLE::default();
    let result = unsafe {
        NotifyUnicastIpAddressChange(
            AF_INET6,
            Some(on_address_change),
            Some(context.cast()),
            true,
            &mut handle,
        )
    };

    if result.0 != 0 {
        logging!(
            warn,
            Type::Network,
            "Failed to watch IPv6 address changes: {}",
            result.0
        );
        unsafe { drop(Box::from_raw(context)) };
        return;
    }

    logging!(info, Type::Network, "IPv6 address watcher started");

    if let Err(error) = std::thread::Builder::new()
        .name("ipv6-address-watch".into())
        .spawn(move || {
            let mut initial = true;
            while rx.recv().is_ok() {
                // DAD transitions arrive in bursts; let them settle first.
                while rx.recv_timeout(Duration::from_millis(250)).is_ok() {}
                let ready = detect_ipv6_ready();
                if initial {
                    initial = false;
                    IPV6_READY.store(ready, Ordering::Release);
                    continue;
                }
                publish_address_change(ready);
            }
        })
    {
        logging!(warn, Type::Network, "Failed to spawn IPv6 address watcher: {error}");
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_address_change(
    context: *const core::ffi::c_void,
    _row: *const windows::Win32::NetworkManagement::IpHelper::MIB_UNICASTIPADDRESS_ROW,
    _notification: windows::Win32::NetworkManagement::IpHelper::MIB_NOTIFICATION_TYPE,
) {
    if context.is_null() {
        return;
    }

    let sender = unsafe { &*context.cast::<std::sync::mpsc::Sender<()>>() };
    let _ = sender.send(());
}

#[cfg(not(windows))]
fn start_polling_watcher() {
    use std::time::Duration;

    if let Err(error) = std::thread::Builder::new().name("ipv6-address-watch".into()).spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(2));
            publish_change(detect_ipv6_ready());
        }
    }) {
        logging!(warn, Type::Network, "Failed to spawn IPv6 address watcher: {error}");
    }
}
