//! Classic Win32 menu mirror. IDs are index paths guarded by top-level versions and path titles.
use crate::{
    payloads::StreamSource,
    stage2::{MenuNode, MenuTree},
};
use anyhow::{Result, ensure};
use windows::{
    Win32::{Foundation::*, UI::WindowsAndMessaging::*},
    core::PWSTR,
};
fn clean_title(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '&' {
            if let Some(c) = chars.next() {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}
pub fn read(source: StreamSource) -> Result<MenuTree> {
    let StreamSource::Window { id } = source else {
        return Ok(MenuTree::default());
    };
    unsafe {
        let hwnd = crate::sizer::hwnd(id);
        ensure!(IsWindow(Some(hwnd)).as_bool(), "menu window closed");
        let menu = GetMenu(hwnd);
        if menu.0.is_null() {
            return Ok(MenuTree {
                window: id,
                nodes: vec![],
            });
        }
        let mut remaining = 4096;
        Ok(MenuTree {
            window: id,
            nodes: walk(menu, "", 0, &mut remaining)?,
        })
    }
}
unsafe fn walk(
    menu: HMENU,
    prefix: &str,
    depth: usize,
    remaining: &mut usize,
) -> Result<Vec<MenuNode>> {
    ensure!(depth < 16, "menu too deep");
    let mut nodes = vec![];
    unsafe {
        for i in 0..GetMenuItemCount(Some(menu)).clamp(0, 500) as u32 {
            if *remaining == 0 {
                break;
            }
            *remaining -= 1;
            let mut text = vec![0u16; 2048];
            let mut info = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_STATE | MIIM_ID | MIIM_SUBMENU | MIIM_STRING,
                dwTypeData: PWSTR(text.as_mut_ptr()),
                cch: 2047,
                ..Default::default()
            };
            GetMenuItemInfoW(menu, i, true, &mut info)?;
            let raw = String::from_utf16_lossy(&text[..(info.cch as usize).min(2047)]);
            let (title, key) = raw
                .split_once('\t')
                .map_or((raw.as_str(), None), |(a, b)| (a, Some(b.to_owned())));
            let id = if prefix.is_empty() {
                i.to_string()
            } else {
                format!("{prefix}.{i}")
            };
            let children = if info.hSubMenu.0.is_null() {
                vec![]
            } else {
                walk(info.hSubMenu, &id, depth + 1, remaining)?
            };
            nodes.push(MenuNode {
                submenu: !info.hSubMenu.0.is_null(),
                id,
                title: clean_title(title),
                shortcut: key,
                enabled: info.fState.0 & MFS_DISABLED.0 == 0,
                separator: info.fType.0 & MFT_SEPARATOR.0 != 0,
                checked: info.fState.0 & MFS_CHECKED.0 != 0,
                command: if info.hSubMenu.0.is_null() && info.wID != u32::MAX {
                    Some(info.wID)
                } else {
                    None
                },
                more: if info.hSubMenu.0.is_null() {
                    0
                } else {
                    (GetMenuItemCount(Some(info.hSubMenu)).max(0) as usize)
                        .saturating_sub(children.len())
                },
                children,
            });
        }
    }
    Ok(nodes)
}
/// Ask the owning application to populate lazy menus, with a bounded cross-process wait.
pub fn prepare(source: StreamSource, path: &str) -> Result<()> {
    let StreamSource::Window { id } = source else {
        return Ok(());
    };
    let indexes = path
        .split('.')
        .map(str::parse::<u32>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(indexes.len() <= 8, "menu too deep to initialize");
    unsafe {
        let hwnd = crate::sizer::hwnd(id);
        let mut menu = GetMenu(hwnd);
        ensure!(!menu.0.is_null(), "window has no classic menu");
        ensure!(
            SendMessageTimeoutW(
                hwnd,
                WM_INITMENU,
                WPARAM(menu.0 as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_NORMAL,
                100,
                None
            )
            .0 != 0,
            "menu initialization timed out"
        );
        for index in indexes {
            let mut info = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_SUBMENU,
                ..Default::default()
            };
            GetMenuItemInfoW(menu, index, true, &mut info)?;
            if info.hSubMenu.0.is_null() {
                break;
            }
            menu = info.hSubMenu;
            ensure!(
                SendMessageTimeoutW(
                    hwnd,
                    WM_INITMENUPOPUP,
                    WPARAM(menu.0 as usize),
                    LPARAM(index as isize),
                    SMTO_ABORTIFHUNG | SMTO_NORMAL,
                    100,
                    None
                )
                .0 != 0,
                "submenu initialization timed out"
            );
        }
    }
    Ok(())
}
pub fn press(window: u32, command: u32) -> Result<()> {
    unsafe {
        PostMessageW(
            Some(crate::sizer::hwnd(window)),
            WM_COMMAND,
            WPARAM(command as usize),
            LPARAM(0),
        )?;
    }
    tracing::info!(window, command, "menu item pressed");
    Ok(())
}
pub fn window_command(id: u32, action: &str) -> Result<()> {
    unsafe {
        let hwnd = crate::sizer::hwnd(id);
        ensure!(IsWindow(Some(hwnd)).as_bool(), "window closed");
        match action {
            "close" => PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))?,
            "minimize" => {
                let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
            }
            "fullScreen" => {
                let _ = ShowWindowAsync(
                    hwnd,
                    if IsZoomed(hwnd).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    },
                );
            }
            "maximize" => {
                let _ = ShowWindowAsync(hwnd, SW_MAXIMIZE);
            }
            "restore" => {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            _ => anyhow::bail!("unknown window command"),
        }
    }
    tracing::info!(id, action, "window command");
    Ok(())
}

/// Owns the UIA fallback on the menu worker's COM apartment.
pub struct Backend {
    uia: crate::uia_menus::Menus,
    classic: bool,
    prepared: bool,
}
impl Backend {
    pub fn new() -> Self {
        Self {
            uia: crate::uia_menus::Menus::new(),
            classic: true,
            prepared: false,
        }
    }
    pub fn read(&mut self, source: StreamSource) -> Result<MenuTree> {
        self.classic = match source {
            StreamSource::Window { id } => unsafe { !GetMenu(crate::sizer::hwnd(id)).0.is_null() },
            _ => true,
        };
        if self.classic {
            self.prepared = false;
            self.uia.clear();
            read(source)
        } else if self.prepared
            && source
                == (StreamSource::Window {
                    id: self.uia.tree.window,
                })
        {
            // prepare already refreshed/validated this snapshot. Rescanning an app root
            // with open Menu flyouts can misclassify popup items as top-level entries.
            Ok(self.uia.tree.clone())
        } else {
            self.prepared = false;
            self.uia.read(source)
        }
    }
    pub fn prepare(&mut self, source: StreamSource, path: &str, tree: &MenuTree) -> Result<()> {
        if self.classic {
            prepare(source, path)
        } else {
            // Even a partial/failed walk can leave a popup open until finish. Do not
            // rescan the root during update_tree in that case either.
            self.prepared = true;
            self.uia.prepare(source, path, tree)
        }
    }
    pub fn press(&self, window: u32, item: &MenuNode) -> Result<()> {
        if self.classic {
            press(
                window,
                item.command
                    .ok_or_else(|| anyhow::anyhow!("not a menu command"))?,
            )
        } else {
            self.uia.press(&item.id, &item.title)
        }
    }
    pub fn name(&self) -> &'static str {
        if self.classic { "hmenu" } else { "uia" }
    }
    pub fn finish(&mut self) {
        self.prepared = false;
        self.uia.finish();
    }
}

impl Default for Backend {
    fn default() -> Self {
        Self::new()
    }
}
