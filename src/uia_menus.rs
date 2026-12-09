//! UIA menu objects never leave the dedicated menu COM thread.
use crate::{
    payloads::StreamSource,
    stage2::{MenuNode, MenuTree},
};
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;

pub struct Menus {
    uia: Option<IUIAutomation>,
    pub tree: MenuTree,
    elements: HashMap<String, IUIAutomationElement>,
    expanded: Vec<IUIAutomationExpandCollapsePattern>,
    popup_menus: Vec<IUIAutomationElement>,
}
impl Menus {
    pub fn new() -> Self {
        Self {
            uia: crate::uia::automation(),
            tree: MenuTree::default(),
            elements: HashMap::new(),
            expanded: vec![],
            popup_menus: vec![],
        }
    }
    fn deadline(start: Instant) -> Result<()> {
        ensure!(
            start.elapsed() < Duration::from_millis(5000),
            "UIA menu deadline exceeded"
        );
        Ok(())
    }
    unsafe fn items(
        &self,
        root: &IUIAutomationElement,
        start: Instant,
    ) -> Result<Vec<IUIAutomationElement>> {
        unsafe {
            Self::deadline(start)?;
            let uia = self
                .uia
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("UI Automation unavailable"))?;
            let item = uia.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_MenuItemControlTypeId.0),
            )?;
            let separator = uia.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_SeparatorControlTypeId.0),
            )?;
            let condition = uia.CreateOrCondition(&item, &separator)?;
            let all = root.FindAll(TreeScope_Descendants, &condition)?;
            let walker = uia.ControlViewWalker()?;
            let mut items = vec![];
            for i in 0..all.Length()?.min(4096) {
                Self::deadline(start)?;
                let element = all.GetElement(i)?;
                let mut parent = walker.GetParentElement(&element)?;
                // Skip descendants of another menu item; wrappers such as Menu/Group are allowed.
                for _ in 0..32 {
                    if uia.CompareElements(&parent, root)?.as_bool() {
                        items.push(element);
                        break;
                    }
                    if parent.CurrentControlType()? == UIA_MenuItemControlTypeId {
                        break;
                    }
                    let Ok(next) = walker.GetParentElement(&parent) else {
                        break;
                    };
                    parent = next;
                }
            }
            Ok(items)
        }
    }
    /// Visit visible popup hosts in desktop Z-order, stopping as soon as the caller
    /// finds a usable menu. Never eagerly walk every process window on a popup poll.
    unsafe fn visit_popup_menus(
        &self,
        process_id: i32,
        start: Instant,
        mut visit: impl FnMut(IUIAutomationElement) -> Result<bool>,
    ) -> Result<()> {
        unsafe {
            Self::deadline(start)?;
            let uia = self.uia.as_ref().unwrap();
            let desktop = uia.GetRootElement()?;
            let process =
                uia.CreatePropertyCondition(UIA_ProcessIdPropertyId, &VARIANT::from(process_id))?;
            let control = uia.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_MenuControlTypeId.0),
            )?;
            let condition = uia.CreateAndCondition(&control, &process)?;
            let hosts = desktop.FindAll(TreeScope_Children, &process)?;
            for i in 0..hosts.Length()?.min(128) {
                Self::deadline(start)?;
                let Ok(host) = hosts.GetElement(i) else {
                    continue;
                };
                if !host.CurrentIsOffscreen().is_ok_and(|v| !v.as_bool()) {
                    continue;
                }
                let Ok(menus) = host.FindAll(TreeScope_Subtree, &condition) else {
                    continue;
                };
                for j in 0..menus.Length()?.min(64) {
                    Self::deadline(start)?;
                    let Ok(menu) = menus.GetElement(j) else {
                        continue;
                    };
                    if menu.CurrentIsOffscreen().is_ok_and(|v| !v.as_bool()) && visit(menu)? {
                        return Ok(());
                    }
                }
            }
            Ok(())
        }
    }
    unsafe fn visible_popup_menus(
        &self,
        process_id: i32,
        start: Instant,
    ) -> Result<Vec<IUIAutomationElement>> {
        let mut found = vec![];
        unsafe {
            self.visit_popup_menus(process_id, start, |menu| {
                found.push(menu);
                Ok(false)
            })?;
        }
        Ok(found)
    }
    unsafe fn popup_items(
        &mut self,
        process_id: i32,
        before: &[IUIAutomationElement],
        start: Instant,
    ) -> Result<Vec<IUIAutomationElement>> {
        unsafe {
            let mut found = None;
            self.visit_popup_menus(process_id, start, |menu| {
                let uia = self.uia.as_ref().unwrap();
                if before
                    .iter()
                    .chain(&self.popup_menus)
                    .any(|old| uia.CompareElements(old, &menu).is_ok_and(|v| v.as_bool()))
                {
                    return Ok(false);
                }
                if let Ok(items) = self.items(&menu, start)
                    && !items.is_empty()
                {
                    found = Some((menu, items));
                    return Ok(true);
                }
                Ok(false)
            })?;
            if let Some((menu, items)) = found {
                self.popup_menus.push(menu);
                return Ok(items);
            }
            Ok(vec![])
        }
    }
    unsafe fn nodes(
        &mut self,
        items: Vec<IUIAutomationElement>,
        prefix: &str,
        start: Instant,
    ) -> Result<Vec<MenuNode>> {
        unsafe {
            let mut nodes = vec![];
            for (index, element) in items.into_iter().take(500).enumerate() {
                Self::deadline(start)?;
                let id = if prefix.is_empty() {
                    index.to_string()
                } else {
                    format!("{prefix}.{index}")
                };
                let expand = element
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                    .ok();
                let submenu = expand
                    .as_ref()
                    .and_then(|p| p.CurrentExpandCollapseState().ok())
                    .is_some_and(|s| s != ExpandCollapseState_LeafNode);
                let invoke = element
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .ok();
                let toggle = element
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .ok();
                let selection = element
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                    .ok();
                let command =
                    (invoke.is_some() || toggle.is_some() || selection.is_some()).then_some(0);
                let shortcut = element.CurrentAcceleratorKey()?.to_string();
                let checked = toggle
                    .and_then(|p| p.CurrentToggleState().ok())
                    .is_some_and(|s| s != ToggleState_Off)
                    || selection
                        .and_then(|p| p.CurrentIsSelected().ok())
                        .is_some_and(|s| s.as_bool());
                nodes.push(MenuNode {
                    id: id.clone(),
                    title: element.CurrentName()?.to_string(),
                    enabled: element.CurrentIsEnabled()?.as_bool(),
                    separator: element.CurrentControlType()? == UIA_SeparatorControlTypeId,
                    checked,
                    shortcut: (!shortcut.is_empty()).then_some(shortcut),
                    children: vec![],
                    more: 0,
                    submenu,
                    command,
                });
                self.elements.insert(id, element);
            }
            Ok(nodes)
        }
    }
    pub fn read(&mut self, source: StreamSource) -> Result<MenuTree> {
        self.read_with_deadline(source, Instant::now())
    }
    fn read_with_deadline(&mut self, source: StreamSource, start: Instant) -> Result<MenuTree> {
        let StreamSource::Window { id } = source else {
            self.clear();
            return Ok(self.tree.clone());
        };
        // Rebuild the top-level proxy map before collecting nodes. Lazy child snapshots
        // remain in the tree, but their COM elements are reacquired only during prepare.
        self.elements.clear();
        if self.tree.window != id {
            self.clear();
        }
        unsafe {
            Self::deadline(start)?;
            let uia = self
                .uia
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("UI Automation unavailable"))?;
            let root = uia.ElementFromHandle(crate::sizer::hwnd(id))?;
            let condition = uia.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_MenuBarControlTypeId.0),
            )?;
            let bar = root
                .FindFirst(TreeScope_Descendants, &condition)
                .unwrap_or(root);
            let items = self.items(&bar, start)?;
            let mut next = MenuTree {
                window: id,
                nodes: self.nodes(items, "", start)?,
            };
            // Preserve lazy snapshots while polling only the top-level signature.
            if self.tree.window == id {
                for node in &mut next.nodes {
                    if let Some(old) = self
                        .tree
                        .nodes
                        .iter()
                        .find(|n| n.id == node.id && n.title == node.title)
                    {
                        node.children = old.children.clone();
                        node.more = old.more;
                    }
                }
            }
            self.tree = next.clone();
            Ok(next)
        }
    }
    pub fn prepare(&mut self, source: StreamSource, path: &str, expected: &MenuTree) -> Result<()> {
        self.finish();
        // Start the walk budget on this worker, after dequeue and popup cleanup.
        // Waiting in the feature request queue never consumes the 5000 ms budget.
        let start = Instant::now();
        self.read_with_deadline(source, start)?;
        let parts: Vec<_> = path.split('.').collect();
        ensure!(parts.len() <= 8, "UIA menu too deep");
        let mut prefix = String::new();
        for part in parts {
            Self::deadline(start)?;
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            let old = expected
                .find(&prefix)
                .ok_or_else(|| anyhow::anyhow!("unknown menu path"))?;
            let node = self
                .tree
                .find(&prefix)
                .ok_or_else(|| anyhow::anyhow!("menu path moved"))?;
            ensure!(node.title == old.title, "menu path renamed");
            let element = self
                .elements
                .get(&prefix)
                .ok_or_else(|| anyhow::anyhow!("UIA menu disappeared"))?
                .clone();
            if node.submenu {
                unsafe {
                    let expand = element
                        .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                            UIA_ExpandCollapsePatternId,
                        )?;
                    let opening =
                        expand.CurrentExpandCollapseState()? != ExpandCollapseState_Expanded;
                    // Expansion can replace the provider element. Keep its PID before opening
                    // so desktop fallback still works when the old child tree becomes stale.
                    let process_id = element.CurrentProcessId()?;
                    let before = if opening && self.popup_menus.is_empty() {
                        self.visible_popup_menus(process_id, start)?
                    } else {
                        vec![]
                    };
                    if opening {
                        expand.Expand()?;
                    }
                    // Record only a successful expansion or an already-open ancestor.
                    // Failed Expand must never trigger cleanup against an unrelated dialog.
                    self.expanded.push(expand.clone());
                    let settling = Instant::now();
                    let (items, found_via) = loop {
                        Self::deadline(start)?;
                        let children = self.items(&element, start).unwrap_or_else(|e| {
                            tracing::debug!(path = %prefix, "UIA child menu unavailable: {e:#}");
                            vec![]
                        });
                        if !children.is_empty() {
                            break (children, "children");
                        }
                        let popup = self.popup_items(process_id, &before, start)?;
                        if !popup.is_empty() {
                            break (popup, "desktop-popup");
                        }
                        if settling.elapsed() >= Duration::from_millis(400) {
                            break (vec![], "empty");
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    };
                    tracing::info!(window = self.tree.window, path = %prefix,
                        found_via, items = items.len(), "UIA menu fetch");
                    self.elements
                        .retain(|id, _| !id.starts_with(&format!("{prefix}.")));
                    let total = items.len();
                    let children = self.nodes(items, &prefix, start)?;
                    fn set(
                        nodes: &mut [MenuNode],
                        path: &str,
                        children: Vec<MenuNode>,
                        more: usize,
                    ) {
                        for n in nodes {
                            if n.id == path {
                                n.children = children;
                                n.more = more;
                                return;
                            }
                            if path.starts_with(&format!("{}.", n.id)) {
                                set(&mut n.children, path, children, more);
                                return;
                            }
                        }
                    }
                    set(
                        &mut self.tree.nodes,
                        &prefix,
                        children,
                        total.saturating_sub(500),
                    );
                }
            }
        }
        Ok(())
    }
    pub fn press(&self, path: &str, title: &str) -> Result<()> {
        unsafe {
            let element = self
                .elements
                .get(path)
                .ok_or_else(|| anyhow::anyhow!("UIA item disappeared"))?;
            ensure!(
                element.CurrentIsEnabled()?.as_bool() && element.CurrentName()? == title,
                "UIA menu changed"
            );
            if let Ok(invoke) =
                element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            {
                invoke.Invoke()?;
            } else if let Ok(toggle) =
                element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            {
                toggle.Toggle()?;
            } else if let Ok(selection) = element
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
            {
                selection.Select()?;
            } else {
                element
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )?
                    .Expand()?;
            }
        }
        tracing::info!(
            window = self.tree.window,
            path,
            found_via = "uia",
            "menu item pressed"
        );
        Ok(())
    }
    pub fn finish(&mut self) {
        for pattern in self.expanded.drain(..).rev() {
            unsafe {
                // Invoke often destroys popup providers or has already collapsed them.
                // Never synthesize Escape: it can cancel the dialog opened by the command.
                if pattern.CurrentExpandCollapseState().is_ok_and(|state| {
                    state == ExpandCollapseState_Expanded
                        || state == ExpandCollapseState_PartiallyExpanded
                }) && let Err(error) = pattern.Collapse()
                {
                    tracing::debug!("UIA menu collapse unavailable: {error:#}");
                }
            }
        }
        self.popup_menus.clear();
        self.elements.retain(|id, _| !id.contains('.'));
    }
    pub fn clear(&mut self) {
        self.finish();
        self.elements.clear();
        self.tree = MenuTree::default();
    }
}
impl Drop for Menus {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Default for Menus {
    fn default() -> Self {
        Self::new()
    }
}
