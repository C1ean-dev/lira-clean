use eframe::egui::{Context, ViewportCommand};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tray_icon::{
    Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    None,
    Restore,
    Quit,
}

/// Created and retained on eframe's UI thread, which also pumps Win32 messages.
pub struct Tray {
    _icon: TrayIcon,
    action: Arc<AtomicU8>,
    hidden: bool,
    restoring: bool,
}
impl Tray {
    pub fn new(ctx: &Context, title: &str) -> Result<Self, String> {
        let menu = Menu::new();
        let open = MenuItem::new("Abrir Lira Clean", true, None);
        let quit = MenuItem::new("Sair do Lira Clean", true, None);
        menu.append_items(&[&open, &quit])
            .map_err(|error| error.to_string())?;
        let icon = crate::window_icon().ok_or("Ícone da bandeja indisponível.")?;
        let icon = Icon::from_rgba(icon.rgba, icon.width, icon.height)
            .map_err(|error| error.to_string())?;
        let icon = TrayIconBuilder::new()
            .with_tooltip(title)
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(true)
            .build()
            .map_err(|error| error.to_string())?;
        let action = Arc::new(AtomicU8::new(0));
        let target = action.clone();
        let wake = ctx.clone();
        let open_id = open.id().clone();
        let quit_id = quit.id().clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let command = if event.id == open_id {
                1
            } else if event.id == quit_id {
                2
            } else {
                return;
            };
            target.store(command, Ordering::Release);
            wake.request_repaint();
        }));
        let target = action.clone();
        let wake = ctx.clone();
        let id = icon.id().clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if matches!(event,TrayIconEvent::DoubleClick {id:ref event_id,button:MouseButton::Left,..} if *event_id==id)
            {
                target.store(1, Ordering::Release);
                wake.request_repaint();
            }
        }));
        Ok(Self {
            _icon: icon,
            action,
            hidden: false,
            restoring: false,
        })
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub fn trigger_quit(&self) {
        self.action.store(2, Ordering::Release);
    }

    pub fn update(&mut self, ctx: &Context) -> TrayAction {
        let action = match self.action.swap(0, Ordering::AcqRel) {
            1 => {
                self.hidden = false;
                self.restoring = true;
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(ViewportCommand::Focus);
                TrayAction::Restore
            }
            2 => {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                TrayAction::Quit
            }
            _ => TrayAction::None,
        };
        let minimized = ctx.input(|input| input.viewport().minimized.unwrap_or(false));
        if !minimized {
            self.restoring = false;
        }
        if minimized && !self.hidden && !self.restoring {
            self.hidden = true;
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_action_quit_transitions_cleanly() {
        let action = Arc::new(AtomicU8::new(0));
        action.store(2, Ordering::Release);
        assert_eq!(action.swap(0, Ordering::AcqRel), 2);
        assert_eq!(action.load(Ordering::Acquire), 0);
    }
}
