//! Interactive-session half of the display broker. Owned by the input thread,
//! alongside Sizer, so move/restore/focus cannot reorder with pointer injection.
use crate::session::Host;
use crate::{
    payloads::{StreamSource, Viewport},
    service::{Request, Response},
    sizer::Sizer,
    vdd::{self, Mode, Rect},
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
#[derive(Debug)]
struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("virtual display preparation cancelled")
    }
}
impl std::error::Error for Cancelled {}

pub struct Stage {
    runtime: tokio::runtime::Runtime,
    host: Arc<Host>,
    active: Option<(String, Mode, Rect)>,
    enabled: bool,
    staged_window: Option<u32>,
    failed_window: Option<u32>,
    failure_note: Option<String>,
    topology_unavailable: bool,
    next_poll: Instant,
}
impl Stage {
    pub fn new(host: Arc<Host>) -> Result<Self> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            host,
            active: None,
            enabled: false,
            staged_window: None,
            failed_window: None,
            failure_note: None,
            topology_unavailable: false,
            next_poll: Instant::now(),
        })
    }
    fn exchange(&self, request: Request) -> Result<Response> {
        self.runtime.block_on(crate::service::exchange(&request))
    }
    fn status(&self, available: bool, on: bool, note: Option<String>) {
        self.host.set_virtual_status(available, on, note);
    }
    fn off(&mut self, sizer: &mut Sizer) {
        self.staged_window = None;
        if self.active.is_some() {
            sizer.restore();
        } // home before display removal
        if self.active.take().is_some()
            && let Err(e) = self.exchange(Request::DisplayOff)
        {
            tracing::warn!("virtual display release: {e:#}");
        }
    }
    fn fail(&mut self, sizer: &mut Sizer, source: StreamSource, error: anyhow::Error) {
        self.off(sizer);
        // DisplayOn may have enabled the device before a topology/placement failure.
        let _ = self.exchange(Request::DisplayOff);
        self.failed_window = match source {
            StreamSource::Window { id } => Some(id),
            _ => None,
        };
        self.topology_unavailable = error.is::<vdd::DisplayUnavailable>();
        let available = self.exchange(Request::Status).is_ok() && !self.topology_unavailable;
        let note = format!(
            "Streaming where the window is: {error}. Choose another window or turn Virtual Display off and on to retry."
        );
        self.failure_note = Some(note.clone());
        self.status(available, false, Some(note));
        tracing::warn!("virtual display fallback: {error:#}");
    }
    pub fn reset(&mut self, sizer: &mut Sizer) {
        sizer.restore();
        self.off(sizer);
        self.enabled = false;
        self.failed_window = None;
        self.failure_note = None;
        self.topology_unavailable = false;
        self.next_poll = Instant::now();
    }
    fn check_cancelled(&self, source: StreamSource) -> Result<()> {
        let desired = self.host.desired.lock().unwrap().clone();
        if self.host.lock_snapshot().reading.protected()
            || self.host.shutdown.load(Ordering::Acquire)
            || !self.host.has_sessions()
            || !desired.settings.virtual_display
            || desired.source != source
        {
            return Err(Cancelled.into());
        }
        Ok(())
    }
    fn cancel(&mut self, sizer: &mut Sizer) {
        // Restore first if already staged. During initial readiness DisplayOn
        // may have succeeded without self.active having been populated yet.
        if self.active.is_some() {
            self.off(sizer);
        } else {
            sizer.restore();
            let _ = self.exchange(Request::DisplayOff);
        }
    }
    fn verify_repair(&self, before: &vdd::RealTopology) -> Result<()> {
        if let Err(e) = vdd::verify_real_topology(before) {
            // Do this before propagating the failure, even if self.active is None.
            let _ = self.exchange(Request::DisplayOff);
            return Err(vdd::DisplayUnavailable::other(e));
        }
        Ok(())
    }
    fn heartbeat(&self, device: &str, mode: Mode) -> Result<()> {
        vdd::require_local_session()?;
        let r = self.exchange(Request::on(mode))?;
        ensure!(
            r.enabled && r.mode == Some(mode) && r.device.as_deref() == Some(device),
            "service display lease was lost"
        );
        Ok(())
    }
    fn wait_display(
        &self,
        source: StreamSource,
        device: &str,
        mode: Mode,
        before: &vdd::RealTopology,
        allow_extend: bool,
    ) -> Result<Rect> {
        // One readiness budget, never reset by either repair. Native Windows
        // calls cannot be interrupted; cancellation is checked on each tick
        // and immediately before a repair and before staging the window.
        let deadline = Instant::now() + Duration::from_secs(12);
        let check = || -> Result<()> {
            self.check_cancelled(source)?;
            if Instant::now() >= deadline {
                return Err(vdd::DisplayUnavailable::other(anyhow::anyhow!(
                    "Windows did not provide a usable virtual display within 12 seconds"
                )));
            }
            Ok(())
        };
        let (mut extended, mut resized) = (false, false);
        let mut settled = None;
        let result = (|| {
            loop {
                check()?;
                match vdd::active_display(device, mode) {
                    Ok((_, rect)) => {
                        check()?;
                        return Ok(rect);
                    }
                    Err(e) => {
                        let unavailable = e.downcast_ref::<vdd::DisplayUnavailable>();
                        let kind = unavailable.map(|u| u.kind);
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(e);
                        }
                        let repairable = matches!(
                            kind,
                            Some(vdd::Unavailable::Cloned | vdd::Unavailable::TooSmall)
                        );
                        if !repairable {
                            settled = None;
                        } else if settled.is_none_or(|(previous, _)| Some(previous) != kind) {
                            settled = kind.map(|kind| (kind, now));
                        }
                        let stable = settled.is_some_and(|(_, since)| {
                            now.duration_since(since) >= Duration::from_millis(400)
                        });
                        if stable
                            && kind == Some(vdd::Unavailable::Cloned)
                            && !extended
                            && allow_extend
                        {
                            if !before.can_extend() {
                                return Err(vdd::DisplayUnavailable::other(anyhow::anyhow!(
                                    "Windows duplicated the virtual display; with more than one monitor Sill leaves the layout to you: press Win+P > Extend"
                                )));
                            }
                            check()?;
                            extended = true;
                            tracing::info!(
                                "Windows duplicated the virtual display; requesting Win+P Extend"
                            );
                            let repair = vdd::extend_desktop();
                            self.verify_repair(before)?;
                            repair?;
                            settled = None;
                        } else if stable && kind == Some(vdd::Unavailable::TooSmall) && !resized {
                            let (gdi, current) = unavailable
                                .and_then(|u| u.resize.as_ref())
                                .context("missing virtual resize context")
                                .map_err(vdd::DisplayUnavailable::other)?;
                            let real =
                                vdd::real_topology().map_err(vdd::DisplayUnavailable::other)?;
                            check()?;
                            resized = true;
                            tracing::info!(
                                gdi,
                                width = mode.width,
                                height = mode.height,
                                fps = mode.fps,
                                "Windows restored a smaller virtual display mode; resizing MttVDD"
                            );
                            let repair = vdd::resize_virtual(gdi, mode, *current, &real);
                            self.verify_repair(before)?;
                            repair?;
                            settled = None;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })();
        // Also check asynchronous drift once readiness succeeds or times out.
        if (extended || resized) && !result.as_ref().err().is_some_and(|e| e.is::<Cancelled>()) {
            self.verify_repair(before)?;
        }
        result
    }
    pub fn fit(
        &mut self,
        sizer: &mut Sizer,
        source: StreamSource,
        viewport: Option<&Viewport>,
        intent: crate::input_policy::PlacementIntent,
        enabled: bool,
        fps: u32,
    ) {
        if self.host.lock_snapshot().reading.protected() {
            self.reset(sizer);
            sizer.restore();
            return;
        }
        let selecting = intent.restores();
        let activate = intent.activates();
        let default_viewport = Viewport::default();
        let normal_viewport = viewport.unwrap_or(&default_viewport);
        let changed = self.enabled != enabled;
        let was_active = self.active.is_some();
        if changed {
            sizer.restore();
            self.off(sizer);
            self.failed_window = None;
            self.failure_note = None;
            self.topology_unavailable = false;
            self.enabled = enabled;
        }
        let window = match source {
            StreamSource::Window { id } => Some(id),
            _ => None,
        };
        if self.failed_window.is_some() && self.failed_window != window {
            self.failed_window = None;
            self.failure_note = None;
            self.topology_unavailable = false;
            self.probe();
        }
        if !enabled || !matches!(source, StreamSource::Window { .. }) {
            self.off(sizer);
            if let Err(e) = sizer.fit(source, normal_viewport, selecting, activate, None) {
                tracing::warn!("resize: {e:#}");
            }
            // Probe again after transitions, clearing an old per-window failure.
            if self.failed_window.is_none() && (changed || was_active) {
                self.probe();
            }
            return;
        }
        if self.failed_window.is_some() {
            if let Err(e) = sizer.fit(source, normal_viewport, selecting, activate, None) {
                tracing::warn!("resize: {e:#}");
            }
            return;
        }
        let result = (|| -> Result<()> {
            let own = crate::sizer::normal_rect(source)?;
            let wanted = vdd::envelope(
                viewport.map(|v| (v.width, v.height)),
                (
                    (own.right - own.left).max(1) as u32,
                    (own.bottom - own.top).max(1) as u32,
                ),
                fps,
            );
            let needs_mode = self
                .active
                .as_ref()
                .is_none_or(|(_, m, _)| !m.contains(wanted));
            if needs_mode {
                // A device cycle can remove/re-enumerate the adapter. Preserve the
                // original real-monitor placement, never a staged intermediate.
                sizer.restore();
                vdd::require_local_session()?;
                self.check_cancelled(source)?;
                let before = vdd::real_topology().map_err(vdd::DisplayUnavailable::other)?;
                self.check_cancelled(source)?;
                let response = self.exchange(Request::on(wanted))?;
                ensure!(
                    response.enabled,
                    "service did not enable the virtual display"
                );
                let device = response.device.context("service returned no device")?;
                let mode = response.mode.context("service returned no display mode")?;
                ensure!(
                    mode.contains(wanted),
                    "service returned an insufficient envelope"
                );
                let rect = self.wait_display(source, &device, mode, &before, true)?;
                self.check_cancelled(source)?;
                // Readiness may consume much of the lease: renew before the
                // first fit, rather than waiting for the next five-second poll.
                self.heartbeat(&device, mode)?;
                tracing::info!(
                    device,
                    width = mode.width,
                    height = mode.height,
                    fps = mode.fps,
                    x = rect.left,
                    y = rect.top,
                    "virtual display ready"
                );
                self.active = Some((device, mode, rect));
            }
            let (_, _, rect) = self.active.as_ref().context("virtual display missing")?;
            let mut fitted = normal_viewport.clone();
            if viewport.is_none() {
                // Before the first VIEWPORT, retain the app's own client size
                // in physical pixels rather than using the normal-mode default.
                let StreamSource::Window { id } = source else {
                    unreachable!()
                };
                let (client_width, client_height) = crate::sizer::client_size(id)?;
                let dpi = crate::displays::enumerate_all()
                    .iter()
                    .find(|d| d.rect.left == rect.left && d.rect.top == rect.top)
                    .map_or(96, |d| d.dpi);
                let factor = dpi as f64 / 96.;
                fitted.width = client_width.max(1) as f64 / factor;
                fitted.height = client_height.max(1) as f64 / factor;
                fitted.scale = Some(1.);
            }
            self.check_cancelled(source)?;
            sizer.fit(
                source,
                &fitted,
                selecting || needs_mode,
                activate,
                Some(*rect),
            )?;
            ensure!(
                self.window_is_on(source),
                "the window refused its virtual display placement"
            );
            self.staged_window = window;
            self.status(true, true, None);
            self.next_poll = Instant::now() + Duration::from_secs(5);
            Ok(())
        })();
        if let Err(e) = result {
            if e.is::<Cancelled>() {
                self.cancel(sizer);
                return;
            }
            self.fail(sizer, source, e);
            if !self.host.lock_snapshot().reading.protected()
                && let Err(e) = sizer.fit(source, normal_viewport, selecting, activate, None)
            {
                tracing::warn!("fallback resize: {e:#}");
            }
        }
    }
    fn window_is_on(&self, source: StreamSource) -> bool {
        let Some((_, _, r)) = &self.active else {
            return false;
        };
        let Ok(w) = crate::sizer::source_rect(source) else {
            return false;
        };
        let inside = (w.right.min(r.right) - w.left.max(r.left)).max(0) as i64
            * (w.bottom.min(r.bottom) - w.top.max(r.top)).max(0) as i64;
        let area = (w.right - w.left).max(1) as i64 * (w.bottom - w.top).max(1) as i64;
        inside * 10 >= area * 9
    }
    fn probe(&mut self) {
        match self.exchange(Request::Status) {
            Ok(_) if self.failed_window.is_none() => self.status(true, false, None),
            Ok(_) => self.status(!self.topology_unavailable, false, self.failure_note.clone()),
            Err(e) => self.status(
                false,
                false,
                Some(format!("Virtual Display unavailable: {e}")),
            ),
        }
        self.next_poll = Instant::now() + Duration::from_secs(5);
    }
    pub fn capture_failed(&mut self, sizer: &mut Sizer, generation: u64, note: String) {
        if self.active.is_none() {
            return;
        }
        let desired = self.host.desired.lock().unwrap().clone();
        if desired.generation != generation {
            return;
        }
        self.fail(sizer, desired.source, anyhow::anyhow!(note));
        let _ = self.host.restart(desired.source);
    }
    pub fn poll(&mut self, sizer: &mut Sizer) {
        let desired = self.host.desired.lock().unwrap().clone();
        if (self.host.lock_snapshot().reading.protected()
            || self.host.shutdown.load(Ordering::Acquire)
            || !self.host.has_sessions()
            || !matches!(desired.source, StreamSource::Window { .. })
            || !desired.settings.virtual_display)
            && self.active.is_some()
        {
            self.off(sizer);
            self.status(true, false, None);
        }
        if self.active.is_some()
            && self.staged_window.is_some()
            && desired.source
                != (StreamSource::Window {
                    id: self.staged_window.unwrap(),
                })
        {
            // The latest Fit is pending. Do not judge the new window against
            // the old window's placement while draining that transition.
            return;
        }
        if self.host.lock_snapshot().reading.protected() {
            sizer.restore();
            return;
        }
        if Instant::now() < self.next_poll {
            return;
        }
        if let Some((device, mode, rect)) = self.active.clone() {
            let source = self.host.desired.lock().unwrap().source;
            let result = (|| {
                self.check_cancelled(source)?;
                self.heartbeat(&device, mode)?;
                let current = match vdd::active_display(&device, mode) {
                    Ok((_, current)) => current,
                    Err(e)
                        if e.downcast_ref::<vdd::DisplayUnavailable>()
                            .is_some_and(|u| u.kind == vdd::Unavailable::TooSmall) =>
                    {
                        let before =
                            vdd::real_topology().map_err(vdd::DisplayUnavailable::other)?;
                        // One resize for this continuously undersized occurrence.
                        // A healthy result permits a later lock/UAC reversion to retry.
                        let current = self.wait_display(source, &device, mode, &before, false)?;
                        self.check_cancelled(source)?;
                        self.heartbeat(&device, mode)?;
                        current
                    }
                    Err(e) => return Err(e),
                };
                ensure!(
                    current == rect && self.window_is_on(source),
                    "the virtual display or window placement was lost"
                );
                Ok(())
            })();
            if let Err(e) = result {
                if e.is::<Cancelled>() {
                    self.cancel(sizer);
                    return;
                }
                self.fail(sizer, source, e);
                let _ = self.host.restart(source); // restart capture at the restored window
            }
            self.next_poll = Instant::now() + Duration::from_secs(5);
        } else {
            self.probe();
        }
    }
    pub fn stop(&mut self, sizer: &mut Sizer) {
        self.off(sizer);
        self.status(false, false, Some("Sill host stopped".into()));
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Sizer is declared after Stage and restores first during unwind.
        // Also release a DisplayOn whose reply/topology check failed mid-flight.
        let _ = self.exchange(Request::DisplayOff);
    }
}
