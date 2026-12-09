//! Listener-scoped Bonjour advertisement. No Bonjour service installation is required.
use crate::{session::Host, stage2};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub struct Discovery {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Discovery {
    pub fn start(host: Arc<Host>, port: u16) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = std::thread::spawn(move || {
            let daemon = match ServiceDaemon::new() {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!("Bonjour daemon: {e}");
                    return;
                }
            };
            // Keep VPN/Tailscale and any other non-loopback interfaces enabled.
            if let Err(e) = daemon.enable_interface(IfKind::All).and_then(|_| {
                daemon.disable_interface(vec![IfKind::LoopbackV4, IfKind::LoopbackV6])
            }) {
                tracing::warn!("Bonjour interfaces: {e}");
            }
            let mut registered: Option<String> = None;
            let mut signature = None;
            while !stopping.load(Ordering::Acquire) && !host.shutdown.load(Ordering::Acquire) {
                let mut addresses: Vec<_> = if_addrs::get_if_addrs()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|i| {
                        !i.is_loopback() && !i.ip().is_unspecified() && !i.ip().is_multicast()
                    })
                    .map(|i| i.ip())
                    .collect();
                addresses.sort();
                addresses.dedup();
                let (key, fingerprint) = {
                    let identity = host.identity.lock().unwrap();
                    (identity.recognition_key, identity.fingerprint)
                };
                let next = (addresses.clone(), key);
                if signature.as_ref() != Some(&next) {
                    // Each registration/update gets a fresh recognition nonce, as HostIdentity.swift does.
                    let txt: std::collections::HashMap<_, _> =
                        stage2::discovery_txt(&key, &rand::random())
                            .into_iter()
                            .collect();
                    let hostname = format!(
                        "sill-{}.local.",
                        crate::identity::mac_id(&fingerprint).to_lowercase()
                    );
                    let name = crate::pairing::safe_text(&host.name, 63);
                    match ServiceInfo::new(
                        "_sill._tcp.local.",
                        &name,
                        &hostname,
                        addresses.as_slice(),
                        port,
                        txt,
                    )
                    .and_then(|service| {
                        let full = service.get_fullname().to_owned();
                        daemon.register(service)?;
                        Ok(full)
                    }) {
                        Ok(full) => {
                            registered = Some(full);
                            signature = Some(next);
                            tracing::info!(port, "Bonjour advertisement registered");
                        }
                        Err(e) => tracing::warn!("Bonjour registration: {e}"),
                    }
                }
                for _ in 0..10 {
                    if stopping.load(Ordering::Acquire) || host.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            if let Some(full) = registered
                && let Ok(done) = daemon.unregister(&full)
            {
                let _ = done.recv_timeout(Duration::from_millis(500));
            }
            if let Ok(done) = daemon.shutdown() {
                let _ = done.recv_timeout(Duration::from_millis(500));
            }
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }
    pub async fn finish(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = tokio::task::spawn_blocking(move || worker.join()).await;
        }
    }
}
impl Drop for Discovery {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
