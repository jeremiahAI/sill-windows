use crate::{
    session::Host,
    stage2::{self, LaunchApp, MenuRequest, MenuTree, WindowCommand},
    wire::{Message, kind},
};
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
use windows::Win32::System::Com::*;
pub struct Request {
    pub arrived: crate::lock_policy::Snapshot,
    pub session: usize,
    pub kind: u8,
    pub payload: Vec<u8>,
    pub output: tokio::sync::mpsc::Sender<Message>,
}
struct MenuSubscriber {
    output: tokio::sync::mpsc::Sender<Message>,
    token: Option<u64>,
}
fn top(host: &Host, tree: &MenuTree, version: u64, token: Option<u64>) -> Result<Message> {
    let windows = host.catalog.borrow();
    let w = windows.iter().find(|w| w.id == tree.window);
    let mut value = tree.top(
        version,
        token,
        w.map_or("", |w| w.app_name.as_str()),
        w.map_or("", |w| w.bundle_id.as_str()),
    );
    if tree.window != 0 && tree.nodes.is_empty() {
        value["note"] = serde_json::json!(
            "This window has no accessible menu. UI Automation did not expose a menu bar."
        );
    }
    Message::json(kind::MAC_MENU, &value)
}
fn update_tree(
    host: &Host,
    tree: &mut MenuTree,
    version: &mut u64,
    subscribers: &HashMap<usize, MenuSubscriber>,
    backend: &mut crate::menus::Backend,
    target: Option<&str>,
    observed: &mut HashMap<String, Vec<String>>,
) -> bool {
    if host.lock_snapshot().reading.protected() {
        if tree.window != 0 || !tree.nodes.is_empty() {
            *tree = MenuTree::default();
            *version += 1;
            observed.clear();
            if let Ok(message) = top(host, tree, *version, None) {
                for subscriber in subscribers.values() {
                    let _ = subscriber.output.try_send(message.clone());
                }
            }
        }
        return false;
    }
    let source = host.desired.lock().unwrap().source;
    match backend.read(source) {
        Ok(next) => {
            let moved = target.is_some_and(|id| {
                observed
                    .get(id)
                    .is_some_and(|titles| next.path_titles(id).as_ref() != Some(titles))
            });
            if tree.refresh(next, target) || moved {
                observed.clear();
                *version += 1;
                if let Ok(message) = top(host, tree, *version, None) {
                    for subscriber in subscribers.values() {
                        let _ = subscriber.output.try_send(message.clone());
                    }
                }
            }
            true
        }
        Err(_) => false,
    }
}
pub fn start(host: Arc<Host>) -> (SyncSender<Request>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::sync_channel::<Request>(64);
    let worker = std::thread::spawn(move || {
        unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return;
            }
        }
        let (shell_tx, shell_rx) = mpsc::sync_channel(16);
        let shell_host = host.clone();
        let shell = std::thread::spawn(move || shell_worker(shell_host, shell_rx));
        let mut backend = crate::menus::Backend::new();
        let mut display_signature = vec![];
        let mut display_poll = Instant::now() - Duration::from_secs(1);
        let mut tree = MenuTree::default();
        let mut version = 1;
        let mut observed = HashMap::new();
        let mut menu_refresh = Instant::now();
        let mut subscribers = HashMap::<usize, MenuSubscriber>::new();
        while !host.shutdown.load(Ordering::Acquire) {
            if let Ok(request) = rx.recv_timeout(Duration::from_millis(25)) {
                let result = (|| -> Result<()> {
                    let gate = host.lock_snapshot();
                    let message = Message::new(request.kind, request.payload.clone());
                    let request_kind = host.request_kind(&message);
                    let decision = crate::lock_policy::decide(
                        request_kind,
                        request.arrived.reading,
                        gate.reading,
                        host.session_paired(request.session),
                    );
                    if decision == crate::lock_policy::Decision::Refuse
                        || (request.arrived.epoch != gate.epoch
                            && !matches!(request_kind, crate::lock_policy::Request::Other))
                    {
                        host.refuse(request.kind);
                        if matches!(request.kind, kind::FETCH_MENU | kind::PRESS_MENU_ITEM) {
                            let _ = request.output.try_send(host.locked_menu(&message)?);
                        }
                        return Ok(());
                    }
                    match request.kind {
                        kind::LAUNCH_APP => {
                            shell_tx
                                .try_send((request.payload.clone(), request.arrived))
                                .map_err(|_| anyhow::anyhow!("app worker busy"))?;
                        }
                        kind::WINDOW_COMMAND => {
                            let command: WindowCommand = serde_json::from_slice(&request.payload)?;
                            ensure!(
                                host.catalog.borrow().iter().any(|w| w.id == command.id),
                                "window no longer listed"
                            );
                            ensure!(
                                !host.lock_snapshot().reading.protected(),
                                "The PC is locked."
                            );
                            crate::menus::window_command(command.id, &command.action)?;
                        }
                        kind::FETCH_MENU | kind::PRESS_MENU_ITEM => {
                            let query: MenuRequest = serde_json::from_slice(&request.payload)?;
                            if host.lock_snapshot().reading.protected() {
                                if query.id.is_none() && request.kind == kind::FETCH_MENU {
                                    subscribers.insert(
                                        request.session,
                                        MenuSubscriber {
                                            output: request.output.clone(),
                                            token: query.token,
                                        },
                                    );
                                }
                                let _ = request.output.try_send(host.locked_menu(&message)?);
                                return Ok(());
                            }
                            let fresh = query.token.is_some()
                                && subscribers.get(&request.session).is_none_or(|s| {
                                    s.token.is_none_or(|t| query.token.unwrap() > t)
                                });
                            if !fresh
                                || (query.id.is_some()
                                    && (query.version != Some(version)
                                        || !subscribers.contains_key(&request.session)))
                            {
                                tracing::info!(
                                    window = tree.window,
                                    path = query.id.as_deref().unwrap_or("top"),
                                    found_via = backend.name(),
                                    kind = request.kind,
                                    items = 0,
                                    pressed = false,
                                    stale = true,
                                    "menu request refused"
                                );
                                if fresh
                                    && let Some(subscriber) = subscribers.get_mut(&request.session)
                                {
                                    subscriber.token = query.token;
                                }
                                let value = serde_json::json!({"version":version,"answering":query.token,"stale":true,"pressed":false,"note":"Open the menus again."});
                                request
                                    .output
                                    .try_send(Message::json(kind::MAC_MENU, &value)?)
                                    .map_err(|_| anyhow::anyhow!("menu response queue full"))?;
                                return Ok(());
                            }
                            // Do not initialize a menu from an expired version or a forged title.
                            let source = host.desired.lock().unwrap().source;
                            let mut timed_out = false;
                            if source == (crate::payloads::StreamSource::Window { id: tree.window })
                                && fresh
                                && query.version == Some(version)
                                && subscribers.contains_key(&request.session)
                                && let Some(item) = query.id.as_deref().and_then(|id| tree.find(id))
                                && query.title.as_deref() == Some(item.title.as_str())
                                && !host.lock_snapshot().reading.protected()
                                && let Err(e) = backend.prepare(source, &item.id, &tree)
                            {
                                tracing::warn!(window = tree.window, path = %item.id, "menu prepare: {e:#}");
                                timed_out = true;
                            }
                            let readable = update_tree(
                                &host,
                                &mut tree,
                                &mut version,
                                &subscribers,
                                &mut backend,
                                query.id.as_deref(),
                                &mut observed,
                            );
                            timed_out |= !readable;
                            let response = if request.kind == kind::FETCH_MENU
                                && query.id.is_none()
                                && fresh
                            {
                                subscribers.insert(
                                    request.session,
                                    MenuSubscriber {
                                        output: request.output.clone(),
                                        token: query.token,
                                    },
                                );
                                let mut response = top(&host, &tree, version, query.token)?;
                                if timed_out {
                                    let mut value: serde_json::Value =
                                        serde_json::from_slice(&response.payload)?;
                                    value["stale"] = serde_json::json!(true);
                                    value["note"] = serde_json::json!(
                                        "The app did not answer its menu request."
                                    );
                                    response = Message::json(kind::MAC_MENU, &value)?;
                                }
                                response
                            } else {
                                let mut reply = tree.reply(
                                    version,
                                    &query,
                                    request.kind == kind::PRESS_MENU_ITEM,
                                );
                                let subscribed =
                                    subscribers.get_mut(&request.session).is_some_and(|s| {
                                        let fresh = query.token.is_some()
                                            && s.token.is_none_or(|t| query.token.unwrap() > t);
                                        if fresh {
                                            s.token = query.token;
                                        }
                                        fresh
                                    });
                                if !subscribed {
                                    reply = serde_json::json!({"version":version,"answering":query.token,"stale":true,"pressed":false,"note":"Open the menus again."});
                                }
                                if timed_out {
                                    reply["pressed"] = serde_json::json!(false);
                                    reply["stale"] = serde_json::json!(true);
                                    reply["note"] = serde_json::json!(
                                        "The app did not answer its menu request."
                                    );
                                    if let Some(object) = reply.as_object_mut() {
                                        object.remove("items");
                                        object.remove("more");
                                    }
                                }
                                if subscribed && reply["pressed"] == true {
                                    let item =
                                        tree.find(query.id.as_deref().unwrap_or("")).unwrap();
                                    ensure!(
                                        !host.lock_snapshot().reading.protected(),
                                        "The PC is locked."
                                    );
                                    if let Err(e) = backend.press(tree.window, item) {
                                        reply["pressed"] = serde_json::json!(false);
                                        tracing::warn!("menu press: {e:#}");
                                    }
                                }
                                // Remember the titles actually exposed to peers, even if later polls refresh the cache.
                                if reply.get("items").is_some()
                                    && let Some(id) = query.id.as_deref()
                                    && let Some(item) = tree.find(id)
                                {
                                    for node in std::iter::once(item).chain(item.children.iter()) {
                                        if let Some(titles) = tree.path_titles(&node.id) {
                                            observed.insert(node.id.clone(), titles);
                                        }
                                    }
                                }
                                Message::json(kind::MAC_MENU, &reply)?
                            };
                            if request.kind == kind::FETCH_MENU {
                                let value: serde_json::Value =
                                    serde_json::from_slice(&response.payload)?;
                                tracing::info!(
                                    window = tree.window,
                                    path = query.id.as_deref().unwrap_or("top"),
                                    found_via = backend.name(),
                                    items = value
                                        .get("items")
                                        .or_else(|| value.get("menus"))
                                        .and_then(|v| v.as_array())
                                        .map_or(0, Vec::len),
                                    "menu fetch reply"
                                );
                            } else {
                                let value: serde_json::Value =
                                    serde_json::from_slice(&response.payload)?;
                                tracing::info!(
                                    window = tree.window,
                                    path = query.id.as_deref().unwrap_or("top"),
                                    found_via = backend.name(),
                                    pressed = value["pressed"].as_bool().unwrap_or(false),
                                    "menu press reply"
                                );
                            }
                            request
                                .output
                                .try_send(response)
                                .map_err(|_| anyhow::anyhow!("menu response queue full"))?;
                        }
                        255 => {
                            subscribers.remove(&request.session);
                        }
                        _ => {}
                    }
                    Ok(())
                })();
                backend.finish();
                if let Err(e) = result {
                    tracing::warn!(kind = request.kind, "feature request: {e:#}");
                }
            }
            if display_poll.elapsed() >= Duration::from_secs(1) {
                display_poll = Instant::now();
                let next: Vec<_> = crate::displays::refresh()
                    .iter()
                    .map(|d| {
                        (
                            d.handle,
                            d.rect.left,
                            d.rect.top,
                            d.rect.right,
                            d.rect.bottom,
                            d.dpi,
                            d.name.clone(),
                        )
                    })
                    .collect();
                if next != display_signature {
                    display_signature = next;
                    let source = host.desired.lock().unwrap().source;
                    if matches!(source, crate::payloads::StreamSource::Desktop {}) {
                        let _ = host.restart(source);
                    } else {
                        host.catalog.send_modify(|_| {});
                    }
                }
            }
            if !subscribers.is_empty() && menu_refresh.elapsed() >= Duration::from_millis(500) {
                menu_refresh = Instant::now();
                subscribers.retain(|_, s| !s.output.is_closed());
                update_tree(
                    &host,
                    &mut tree,
                    &mut version,
                    &subscribers,
                    &mut backend,
                    None,
                    &mut observed,
                );
            }
            // Pump native messages for Win32 menu/window providers.
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::*;
                let mut m = MSG::default();
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            }
        }
        drop(backend);
        drop(shell_tx);
        let _ = shell.join();
        unsafe {
            CoUninitialize();
        }
    });
    (tx, worker)
}
pub fn addresses(host: Arc<Host>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut last = vec![];
        let mut refresh = Instant::now() - Duration::from_secs(30);
        while !host.shutdown.load(Ordering::Acquire) {
            if refresh.elapsed() >= Duration::from_secs(15) {
                refresh = Instant::now();
                let next = crate::host_addresses();
                if next != last {
                    last = next;
                    if let Ok(value) =
                        stage2::mac_info(&host.identity.lock().unwrap(), &host.name, &last, 7455)
                        && let Ok(message) = Message::json(kind::MAC_INFO, &value)
                    {
                        host.publish("info", message);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })
}

/// Shell extension work cannot hold up interactive menus or window commands.
fn shell_worker(host: Arc<Host>, rx: mpsc::Receiver<(Vec<u8>, crate::lock_policy::Snapshot)>) {
    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
            return;
        }
    }
    let mut apps = vec![];
    let mut icon_index = 0;
    let mut app_refresh = Instant::now() - Duration::from_secs(61);
    let mut icon_refresh = Instant::now();
    let mut launch_pending: Option<(Instant, u32, Vec<u32>, u32)> = None;
    while !host.shutdown.load(Ordering::Acquire) {
        if let Ok((bytes, arrived)) = rx.recv_timeout(Duration::from_millis(25)) {
            if arrived != host.lock_snapshot() || arrived.reading.protected() {
                host.refuse(kind::LAUNCH_APP);
                continue;
            }
            let result = (|| -> Result<()> {
                let launch: LaunchApp = serde_json::from_slice(&bytes)?;
                ensure!(
                    apps.iter()
                        .any(|a: &stage2::AppInfo| a.bundle_id == launch.bundle_id),
                    "app no longer installed"
                );
                let before = host.catalog.borrow().iter().map(|w| w.id).collect();
                let foreground = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as usize as u32
                };
                ensure!(
                    arrived == host.lock_snapshot() && !arrived.reading.protected(),
                    "The PC is locked."
                );
                let pid = crate::apps::launch(&launch.bundle_id)?;
                ensure!(
                    arrived == host.lock_snapshot(),
                    "PC changed desktop during launch"
                );
                launch_pending = Some((Instant::now(), pid, before, foreground));
                Ok(())
            })();
            if let Err(e) = result {
                tracing::warn!("launch: {e:#}");
            }
        }
        if host.lock_snapshot().reading.protected() {
            launch_pending = None;
        }
        if let Some((started, pid, before, old_foreground)) = &launch_pending {
            let foreground = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as usize as u32
            };
            let candidate = host
                .catalog
                .borrow()
                .iter()
                .find(|w| {
                    let mut window_pid = 0;
                    unsafe {
                        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                            crate::sizer::hwnd(w.id),
                            Some(&mut window_pid),
                        );
                    }
                    (*pid != 0 && window_pid == *pid)
                        || (w.id == foreground
                            && (!before.contains(&w.id) || foreground != *old_foreground))
                })
                .map(|w| w.id);
            if let Some(id) = candidate {
                host.select(crate::payloads::StreamSource::Window { id });
                launch_pending = None;
            } else if started.elapsed() > Duration::from_secs(8) {
                launch_pending = None;
            }
        }
        if host.has_sessions()
            && !host.lock_snapshot().reading.locked()
            && app_refresh.elapsed() >= Duration::from_secs(60)
        {
            app_refresh = Instant::now();
            match crate::apps::list() {
                Ok(next) => {
                    if next != apps {
                        host.icons.lock().unwrap().retain(|key, _| {
                            next.iter()
                                .any(|a| key == &format!("app-icon:{}", a.bundle_id))
                        });
                        apps = next;
                        icon_index = 0;
                        if let Ok(message) = Message::json(kind::APP_LIST, &apps) {
                            host.publish("apps", message);
                        }
                    }
                }
                Err(e) => tracing::warn!("AppsFolder enumeration: {e:#}"),
            }
        }
        if host.has_sessions()
            && !host.lock_snapshot().reading.locked()
            && icon_refresh.elapsed() >= Duration::from_millis(500)
            && icon_index < apps.len().min(512)
        {
            icon_refresh = Instant::now();
            let app = &apps[icon_index];
            icon_index += 1;
            if host
                .icons
                .lock()
                .unwrap()
                .contains_key(&format!("app-icon:{}", app.bundle_id))
            {
                continue;
            }
            if let Ok(png) = crate::apps::icon(&app.bundle_id)
                && let Ok(blob) = stage2::icon_blob(&app.bundle_id, &png)
            {
                host.publish(
                    &format!("app-icon:{}", app.bundle_id),
                    Message::new(kind::APP_ICON, blob),
                );
            }
        }

        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::*;
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    unsafe {
        CoUninitialize();
    }
}
