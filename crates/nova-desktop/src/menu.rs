use crate::controller::Event;
use crate::view::{Action, Page};

#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Separator,
    Open = 500,
    Hide,
    Quit,
    Library,
    Transfers,
    Peers,
    Create,
    Follow,
    Refresh,
    Settings,
    About,
}

use Command::*;

pub const BAR: &[(&str, &[Command])] = &[
    ("&File", &[Settings, Separator, Hide, Quit]),
    ("&View", &[Library, Transfers, Peers, Create, Follow, Separator, Refresh]),
    ("&Help", &[About]),
];
pub const TRAY: &[Command] = &[Open, Separator, Transfers, Peers, Separator, Settings, Separator, Quit];

impl Command {
    pub fn label(self) -> &'static str {
        match self {
            Separator => "",
            Open => "&Open Nova",
            Hide if cfg!(target_os = "macos") => "Hide to menu bar",
            Hide => "&Minimize to tray",
            Quit => "&Quit",
            Library => "&All files",
            Transfers => "&Transfers",
            Peers => "&Peers",
            Create => "&Create index",
            Follow => "&Follow index",
            Refresh => "&Refresh",
            Settings => "&Settings…",
            About => "&About Nova",
        }
    }

    pub fn shortcut(self) -> Option<&'static str> {
        Some(match self {
            Create => "Ctrl+N",
            Follow => "Ctrl+F",
            Peers => "Ctrl+P",
            Refresh => "F5",
            Settings => "Ctrl+,",
            About => "F1",
            Quit => "Ctrl+Q",
            _ => return None,
        })
    }

    /// The page it shows. The menu has a check mark beside the current one.
    pub fn page(self) -> Option<Page> {
        Some(match self {
            Library => Page::Library,
            Transfers => Page::Transfers,
            Peers => Page::Peers,
            Create => Page::Create,
            Follow => Page::Follow,
            _ => return None,
        })
    }

    pub fn event(self) -> Option<Event> {
        Some(match self {
            Refresh => Event::Run(Action::Refresh, None),
            Settings => Event::Run(Action::Settings, None),
            About => Event::Run(Action::About, None),
            Quit => Event::Quit,
            _ => Event::Go(self.page()?),
        })
    }
}
