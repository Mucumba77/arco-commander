use super::{App, lister};
use crate::{Colors, TerminalWindow, display_path};
use arco_app::console::{self, Output, Session};
use slint::{ComponentHandle, Timer, TimerMode, platform::Key};
use std::{cell::RefCell, io, rc::Rc, time::Duration};

struct State {
    session: Session,
    timer: Timer,
    dirty: bool,
    ended: bool,
}

impl State {
    fn scroll(&mut self, delta: i32) {
        let parser = &mut self.session.parser;
        let offset = parser
            .screen()
            .scrollback()
            .saturating_add_signed(delta as isize);
        parser.screen_mut().set_scrollback(offset);
        self.dirty = true;
    }
    fn send(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.session.parser.screen().scrollback() != 0 {
            self.scroll(i32::MIN);
        }
        self.session.send(bytes)
    }
    fn action(&mut self, action: &str) -> io::Result<()> {
        let screen = self.session.parser.screen();
        match action {
            "copy" => arco_windows::copy_text(&screen.contents()),
            "paste" => self.send(console::paste(
                &arco_windows::paste_text()?,
                screen.bracketed_paste(),
            )?),
            "stop" => self.send(vec![3]),
            _ => Ok(()),
        }
    }
    fn tick(&mut self, window: &TerminalWindow) {
        for _ in 0..16 {
            match self.session.output.try_recv() {
                Ok(Output::Bytes(bytes)) => {
                    self.session.update(&bytes);
                    self.dirty = true;
                }
                Ok(Output::Exit(message)) => {
                    window.set_status(message.into());
                    window.set_ended(true);
                    self.ended = true;
                    self.timer.stop();
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if !self.ended {
                        window.set_status(
                            crate::locale::tr("Verbindung zum Terminal beendet.").into(),
                        );
                        window.set_ended(true);
                        self.ended = true;
                        self.timer.stop();
                    }
                    break;
                }
            }
        }
        let resized = !self.ended
            && self
                .session
                .fit(window.get_rows() as u16, window.get_columns() as u16);
        if self.dirty || resized {
            let screen = self.session.parser.screen();
            window.set_display(lister::lines(console::render(screen)));
            if !self.ended {
                let offset = screen.scrollback();
                window.set_status(if offset == 0 {
                    crate::locale::tr("Interaktive Sitzung").into()
                } else {
                    format!("Verlauf · {offset} Zeilen zurück").into()
                });
            }
            self.dirty = false;
        }
    }
}

impl App {
    pub(crate) fn open_terminal(&mut self, cmd: bool) {
        if !self.current().is_local() {
            self.status("Wähle einen lokalen Ordner für das Terminal.");
            return;
        }
        let path = self.current().path.clone();
        let window = match TerminalWindow::new() {
            Ok(window) => window,
            Err(e) => {
                self.status(format!("Terminalfenster konnte nicht geöffnet werden. {e}"));
                return;
            }
        };
        let session = match Session::spawn(path.clone(), cmd) {
            Ok(session) => session,
            Err(e) => {
                self.status(format!("Terminal konnte nicht gestartet werden. {e}"));
                return;
            }
        };
        let state = Rc::new(RefCell::new(Some(State {
            session,
            timer: Timer::default(),
            dirty: true,
            ended: false,
        })));
        window
            .global::<Colors>()
            .set_light(self.ui().global::<Colors>().get_light());
        window
            .global::<Colors>()
            .set_accent_index(self.profile.accent.into());
        window.set_shell(if cmd { "CMD" } else { "PowerShell" }.into());
        window.set_cwd(display_path(&path).into());
        let weak = window.as_weak();
        let handle = state.clone();
        window.on_send_key(move |text, ctrl, alt, shift| {
            if let Some(s) = handle.borrow_mut().as_mut() {
                let bytes = key(
                    &text,
                    ctrl,
                    alt,
                    shift,
                    s.session.parser.screen().application_cursor(),
                );
                if let Err(e) = s.send(bytes)
                    && let Some(w) = weak.upgrade()
                {
                    w.set_status(e.to_string().into());
                }
            }
        });
        let weak = window.as_weak();
        let handle = state.clone();
        window.on_action(move |action| {
            if let Some(s) = handle.borrow_mut().as_mut()
                && let Some(w) = weak.upgrade()
            {
                if let Err(e) = s.action(&action) {
                    w.set_status(e.to_string().into());
                } else if action == "copy" {
                    w.set_status(crate::locale::tr("Sichtbare Ausgabe kopiert").into());
                }
            }
        });
        let weak = window.as_weak();
        let handle = state.clone();
        window.on_scroll(move |delta| {
            if let Some(s) = handle.borrow_mut().as_mut()
                && let Some(w) = weak.upgrade()
            {
                s.scroll(delta);
                s.tick(&w);
            }
        });
        let weak = window.as_weak();
        let handle = state.clone();
        window.on_close_terminal(move || {
            handle.borrow_mut().take();
            if let Some(w) = weak.upgrade() {
                let _ = w.hide();
            }
        });
        let handle = state.clone();
        window.window().on_close_requested(move || {
            handle.borrow_mut().take();
            slint::CloseRequestResponse::HideWindow
        });
        if let Err(e) = window.show() {
            self.status(e.to_string());
            return;
        }
        let weak = window.as_weak();
        let handle = Rc::downgrade(&state);
        if let Some(s) = state.borrow().as_ref() {
            s.timer
                .start(TimerMode::Repeated, Duration::from_millis(32), move || {
                    if let (Some(handle), Some(w)) = (handle.upgrade(), weak.upgrade())
                        && let Some(s) = handle.borrow_mut().as_mut()
                    {
                        s.tick(&w);
                    }
                });
        }
        self.terminals.push(window);
    }
}

fn key(text: &str, ctrl: bool, alt: bool, shift: bool, app: bool) -> Vec<u8> {
    let Some(c) = text.chars().next() else {
        return vec![];
    };
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    for (k, last) in [
        (Key::UpArrow, 'A'),
        (Key::DownArrow, 'B'),
        (Key::RightArrow, 'C'),
        (Key::LeftArrow, 'D'),
        (Key::Home, 'H'),
        (Key::End, 'F'),
        (Key::F1, 'P'),
        (Key::F2, 'Q'),
        (Key::F3, 'R'),
        (Key::F4, 'S'),
    ] {
        if c == char::from(k) {
            return if modifier > 1 {
                format!("\x1b[1;{modifier}{last}")
            } else if app || last >= 'P' {
                format!("\x1bO{last}")
            } else {
                format!("\x1b[{last}")
            }
            .into_bytes();
        }
    }
    for (k, n) in [
        (Key::Insert, 2),
        (Key::Delete, 3),
        (Key::PageUp, 5),
        (Key::PageDown, 6),
        (Key::F5, 15),
        (Key::F6, 17),
        (Key::F7, 18),
        (Key::F8, 19),
        (Key::F9, 20),
        (Key::F10, 21),
        (Key::F11, 23),
        (Key::F12, 24),
    ] {
        if c == char::from(k) {
            return if modifier > 1 {
                format!("\x1b[{n};{modifier}~")
            } else {
                format!("\x1b[{n}~")
            }
            .into_bytes();
        }
    }
    let mut bytes = match c {
        '\n' | '\r' => vec![13],
        '\u{8}' => vec![if ctrl { 8 } else { 127 }],
        '\u{19}' => b"\x1b[Z".to_vec(),
        '\t' if shift => b"\x1b[Z".to_vec(),
        '\t' | '\x1b' => vec![c as u8],
        '\u{10}'..='\u{18}' | '\u{f700}'..='\u{f8ff}' => return vec![],
        ' ' if ctrl && !alt => vec![0],
        _ if ctrl && !alt && ('@'..='_').contains(&c.to_ascii_uppercase()) => vec![c as u8 & 31],
        _ => text.as_bytes().to_vec(),
    };
    if alt && !ctrl {
        bytes.insert(0, 27);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_key_sequences() {
        assert_eq!(key("c", true, false, false, false), [3]);
        assert_eq!(key("@", true, true, false, false), b"@");
        assert_eq!(key("\n", false, false, false, false), b"\r");
        assert_eq!(key("\t", false, false, true, false), b"\x1b[Z");
        let up = char::from(Key::UpArrow).to_string();
        assert_eq!(key(&up, false, false, false, true), b"\x1bOA");
        assert_eq!(key(&up, true, false, false, false), b"\x1b[1;5A");
    }
}
