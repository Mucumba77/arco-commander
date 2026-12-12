//! A persistent pseudo-console. No blocking reads, process waits or writes on the UI thread.
use crate::canvas_text::Line;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::Duration,
};

#[derive(Default)]
pub struct Replies(Vec<u8>);
impl vt100::Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        _: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if c == 'n' && params.first().and_then(|p| p.first()) == Some(&6) {
            let (r, col) = screen.cursor_position();
            self.0
                .extend_from_slice(format!("\x1b[{};{}R", r + 1, col + 1).as_bytes());
        }
    }
}
pub enum Output {
    Bytes(Vec<u8>),
    Exit(String),
}
pub struct Session {
    pub parser: vt100::Parser<Replies>,
    pub output: Receiver<Output>,
    input: SyncSender<Vec<u8>>,
    resize: SyncSender<(u16, u16)>,
}
impl Session {
    pub fn spawn(path: PathBuf, cmd: bool) -> io::Result<Self> {
        let (input, keys) = mpsc::sync_channel(256);
        let (output_tx, output) = mpsc::sync_channel(64);
        let (resize, sizes) = mpsc::sync_channel(8);
        thread::Builder::new()
            .name("arco-conpty".into())
            .spawn(move || {
                let result = run(path, cmd, keys, sizes, output_tx.clone());
                let _ = output_tx.send(Output::Exit(
                    result.unwrap_or_else(|e| format!("Terminalfehler · {e}")),
                ));
            })?;
        Ok(Self {
            parser: vt100::Parser::new_with_callbacks(28, 100, 5000, Replies::default()),
            output,
            input,
            resize,
        })
    }
    pub fn send(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.input
            .try_send(bytes)
            .map_err(|_| io::Error::other("Terminal belegt oder beendet."))
    }
    pub fn update(&mut self, data: &[u8]) {
        self.parser.process(data);
        let reply = std::mem::take(&mut self.parser.callbacks_mut().0);
        if !reply.is_empty() {
            let _ = self.send(reply);
        }
    }
    pub fn fit(&mut self, rows: u16, cols: u16) -> bool {
        if (rows, cols) == self.parser.screen().size()
            || self.resize.try_send((rows, cols)).is_err()
        {
            return false;
        }
        self.parser.screen_mut().set_size(rows, cols);
        true
    }
}
fn size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}
fn run(
    path: PathBuf,
    cmd: bool,
    keys: Receiver<Vec<u8>>,
    sizes: Receiver<(u16, u16)>,
    tx: SyncSender<Output>,
) -> io::Result<String> {
    let system = PathBuf::from(
        std::env::var_os("SystemRoot")
            .ok_or_else(|| io::Error::other("Windows-Verzeichnis fehlt."))?,
    )
    .join("System32");
    let mut command = CommandBuilder::new(system.join(if cmd {
        "cmd.exe"
    } else {
        r"WindowsPowerShell\v1.0\powershell.exe"
    }));
    command.arg(if cmd { "/D" } else { "-NoLogo" });
    command.cwd(path);
    command.env("TERM", "xterm-256color");
    let pair = native_pty_system()
        .openpty(size(28, 100))
        .map_err(io::Error::other)?;
    let mut reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
    let mut writer = pair.master.take_writer().map_err(io::Error::other)?;
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(io::Error::other)?;
    drop(pair.slave);
    let drain = thread::spawn(move || {
        let mut buffer = [0; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(Output::Bytes(buffer[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    thread::spawn(move || {
        while let Ok(bytes) = keys.recv() {
            if writer
                .write_all(&bytes)
                .and_then(|_| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let status = loop {
        if let Some(exit) = child.try_wait()? {
            break exit;
        }
        match sizes.recv_timeout(Duration::from_millis(50)) {
            Ok((r, c)) => {
                let _ = pair.master.resize(size(r, c));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.kill();
                break child.wait()?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    };
    drop(pair.master);
    let _ = drain.join();
    Ok(format!("Sitzung beendet · Exitcode {}", status.exit_code()))
}
const PALETTE: [u32; 16] = [
    0x151d2b, 0xf07178, 0x68d391, 0xf6c177, 0x7aa2f7, 0xc792ea, 0x62dfc0, 0xd3dfeb, 0x8394ad,
    0xff8585, 0xa0e7af, 0xffdf96, 0x9ec8ff, 0xd6acff, 0x94f8ed, 0xffffff,
];
pub fn colour(c: vt100::Color, default: u32) -> u32 {
    0xff000000
        | match c {
            vt100::Color::Default => default,
            vt100::Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
            vt100::Color::Idx(i @ 0..=15) => PALETTE[i as usize],
            vt100::Color::Idx(i @ 16..=231) => {
                let i = i - 16;
                let scale = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
                u32::from_be_bytes([0, scale(i / 36), scale(i / 6 % 6), scale(i % 6)])
            }
            vt100::Color::Idx(i) => u32::from(i - 232) * 0x0a0a0a + 0x080808,
        }
}
pub fn render(screen: &vt100::Screen) -> Vec<Line> {
    let (rows, cols) = screen.size();
    let cursor = screen.cursor_position();
    (0..rows)
        .map(|row| {
            let mut line = Line::default();
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let mut ink = colour(cell.fgcolor(), 0xe2ebf5);
                let mut bg = colour(cell.bgcolor(), 0x0d1421);
                if cell.inverse() {
                    std::mem::swap(&mut ink, &mut bg);
                }
                if !screen.hide_cursor() && screen.scrollback() == 0 && cursor == (row, col) {
                    ink = 0xff0d1421;
                    bg = 0xff62dfc0;
                }
                line.push(
                    if cell.has_contents() {
                        cell.contents()
                    } else {
                        " "
                    },
                    if cell.is_wide() { 2 } else { 1 },
                    ink,
                    bg,
                    cell.bold(),
                );
            }
            line
        })
        .collect()
}
pub fn paste(value: &str, bracketed: bool) -> io::Result<Vec<u8>> {
    if value.len() > 1024 * 1024 || value.chars().any(|c| c.is_control() && c != '\t') {
        return Err(io::Error::other(
            "Bitte nur eine Zeile ohne Steuerzeichen einfügen.",
        ));
    }
    Ok(if bracketed {
        format!("\x1b[200~{value}\x1b[201~").into_bytes()
    } else {
        value.as_bytes().to_vec()
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ansi_cursor_colour_and_resize() {
        let mut p = vt100::Parser::new(4, 20, 20);
        p.process(b"abc\r\x1b[31mZ\x1b[0m");
        let grid = render(p.screen());
        assert_eq!(grid[0].runs[0].text, "Z");
        assert_eq!(grid[0].runs[0].ink, 0xfff07178);
        assert_eq!(grid[0].runs[1].background, 0xff62dfc0);
        p.screen_mut().set_size(8, 28);
        assert_eq!(render(p.screen()).len(), 8);
        assert_eq!(colour(vt100::Color::Idx(231), 0), 0xffffffff);
    }
    #[test]
    fn control_sequences_do_not_enter_pasted_commands() {
        assert!(paste("x\r\nnext", false).is_err());
        assert!(paste("\x1b[201~", true).is_err());
        assert_eq!(paste("Ä", true).unwrap(), "\x1b[200~Ä\x1b[201~".as_bytes());
    }
}
