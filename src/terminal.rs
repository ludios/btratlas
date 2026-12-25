//! The terminal: what it sends, and what it can show.

use crate::sixel;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether everything has to be drawn again, because the terminal may have changed its size, or lost
/// what it showed.
static REDRAW: AtomicBool = AtomicBool::new(true);
/// Whether a signal has asked the program to end.
static STOP: AtomicBool = AtomicBool::new(false);
/// The terminal's settings from before `Terminal::take`.
static SETTINGS: OnceLock<libc::termios> = OnceLock::new();

extern "C" fn on_redraw(_signal: libc::c_int) {
    REDRAW.store(true, Ordering::Relaxed);
}

extern "C" fn on_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Asks the terminal for its attributes (DA1), how many pixels its characters have, how large an image
/// can be, how many colors it can have, and whether the mouse can be reported in pixels. A terminal
/// answers in what it sends as input, if it knows the question.
const QUESTIONS: &str = "\x1b[c\x1b[16t\x1b[?2;1;0S\x1b[?1;1;0S\x1b[?1016$p";

/// The alternate screen, without a cursor, and with presses, releases and drags of the mouse.
const BEGIN: &str = "\x1b[?1049h\x1b[?25l\x1b[?1002h\x1b[?1006h";
const END: &str = "\x1b[?1016l\x1b[?1006l\x1b[?1002l\x1b[?25h\x1b[?1049l";

/// A key that isn't a character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Special {
    Up,
    Down,
    Right,
    Left,
    Home,
    PageUp,
    PageDown,
}

/// What the mouse did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Press,
    /// The left button is down, and the mouse moved.
    Drag,
    Release,
    WheelUp,
    WheelDown,
}

/// Something that the user did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    Key(char),
    Special(Special),
    /// With where the mouse is: how many characters from the left, and how many lines from the top. The
    /// fraction is where in the character.
    Mouse(Button, f64, f64),
}

/// What the terminal can show.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Abilities {
    pub sixels: bool,
    /// How many pixels wide and high its characters are.
    pub character: Option<(usize, usize)>,
    /// How many pixels wide and high an image can be.
    pub limit: Option<(usize, usize)>,
    /// How many colors an image can have, if the terminal says.
    pub colors: Option<usize>,
    /// Whether it can report the mouse in pixels.
    pub precise_mouse: bool,
}

impl Abilities {
    /// Whether the map can have pixels, and isn't limited to characters.
    pub fn has_pixels(&self) -> bool {
        self.sixels && self.character.is_some() && self.colors.is_none_or(|colors| colors >= 16)
    }
}

/// Where the bytes that the terminal sends are in an escape sequence.
#[derive(Default)]
enum Escape {
    #[default]
    Outside,
    /// After ESC.
    Begun,
    /// After ESC [ and these bytes, until the sequence's last byte, which is one from @ to ~.
    Csi(Vec<u8>),
    /// After ESC O, which one more byte follows.
    Ss3,
}

/// Turns the bytes that the terminal sends into inputs and abilities.
#[derive(Default)]
struct Decoder {
    escape: Escape,
    abilities: Abilities,
}

impl Decoder {
    /// Take the next byte. Returns the input that it completes, if any.
    fn take(&mut self, byte: u8) -> Option<Input> {
        match (std::mem::take(&mut self.escape), byte) {
            // Wherever it comes: some terminals send Alt with an arrow key as ESC ESC [ A.
            (_, 0x1b) => self.escape = Escape::Begun,
            (Escape::Begun, b'[') => self.escape = Escape::Csi(Vec::new()),
            (Escape::Begun, b'O') => self.escape = Escape::Ss3,
            (Escape::Csi(mut text), byte) => {
                text.push(byte);
                let is_last = (0x40..=0x7e).contains(&byte);
                // No sequence that we know is longer.
                let is_known = text.len() <= 256;
                if is_last && is_known {
                    return self.sequence(&String::from_utf8_lossy(&text));
                }
                if !is_last {
                    text.truncate(256);
                    self.escape = Escape::Csi(text);
                }
            }
            // Arrow keys and Home.
            (Escape::Ss3, byte) if byte.is_ascii_uppercase() => return self.sequence(&char::from(byte).to_string()),
            // All of our keys are ASCII.
            (Escape::Outside, byte) if byte.is_ascii() => return Some(Input::Key(char::from(byte))),
            (Escape::Outside | Escape::Begun | Escape::Ss3, _) => {}
        }
        None
    }

    /// Take in `text`, an escape sequence without its ESC [. Returns the input that it is, if it is one.
    fn sequence(&mut self, text: &str) -> Option<Input> {
        let last = text.chars().last()?;
        // The last one is what the others are for.
        let without_last = &text[..text.len() - last.len_utf8()];
        let numbers = |text: &str| -> Option<Vec<usize>> { text.split(';').map(|number| number.parse().ok()).collect() };
        if let Some(event) = without_last.strip_prefix('<') {
            let event = numbers(event)?;
            let &[buttons, x, y] = &event[..] else {
                return None;
            };
            // Shift, Alt and Ctrl don't matter.
            let button = match (buttons & !(4 | 8 | 16), last) {
                (0, 'M') => Button::Press,
                (32, 'M') => Button::Drag,
                (0 | 32, 'm') => Button::Release,
                (64, 'M') => Button::WheelUp,
                (65, 'M') => Button::WheelDown,
                _ => return None,
            };
            // Both count from 1.
            let x = x.max(1) as f64 - 1.0;
            let y = y.max(1) as f64 - 1.0;
            return Some(match self.abilities.character.filter(|_| self.abilities.precise_mouse) {
                Some((width, height)) => Input::Mouse(button, (x + 0.5) / width as f64, (y + 0.5) / height as f64),
                None => Input::Mouse(button, x + 0.5, y + 0.5),
            });
        }
        if let Some(answer) = without_last.strip_prefix('?') {
            if last == 'c' {
                // The first is the kind of terminal, and 4 among the others is for sixels.
                self.abilities.sixels = answer.split(';').skip(1).any(|attribute| attribute == "4");
            } else if last == 'y' {
                // 1 is for a mode that is on, and 2 for one that is off, but could be on.
                self.abilities.precise_mouse = answer == "1016;1$" || answer == "1016;2$";
            } else if last == 'S' {
                match numbers(answer)?[..] {
                    // With fewer than 16, the map's colors can't be told apart.
                    [1, 0, colors] => self.abilities.colors = Some(colors),
                    // Some terminals may answer 0 for no limit.
                    [2, 0, width, height] => self.abilities.limit = (width.min(height) >= 100).then_some((width, height)),
                    _ => {}
                }
            }
            return None;
        }
        // An arrow key with Shift, Alt or Ctrl is the same with 1;N before the letter.
        let special = match (text.split(';').next()?, last) {
            (_, 'A') => Special::Up,
            (_, 'B') => Special::Down,
            (_, 'C') => Special::Right,
            (_, 'D') => Special::Left,
            (_, 'H') | ("1~" | "7~", _) => Special::Home,
            ("5~" | "5", '~') => Special::PageUp,
            ("6~" | "6", '~') => Special::PageDown,
            ("6", 't') => {
                if let [6, height, width] = numbers(without_last)?[..] {
                    // A line has room for a band of sixels, and no font is larger than this.
                    self.abilities.character = ((sixel::BAND..=1000).contains(&height) && (1..=1000).contains(&width)).then_some((width, height));
                }
                return None;
            }
            _ => return None,
        };
        Some(Input::Special(special))
    }
}

/// The terminal while the viewer has it: without echo or line editing, showing its alternate screen, the
/// cursor hidden, and with the mouse. Dropping this gives the terminal back as it was.
pub struct Terminal {
    /// Unlike io::stdin(), which reads ahead into a buffer that `poll` can't see, this reads only what it
    /// is asked for.
    input: File,
    decoder: Decoder,
}

impl Terminal {
    /// Fails unless standard input is a terminal. Standard output has to be one too, which the caller checks.
    pub fn take() -> Result<Terminal, String> {
        let explain = |error: io::Error| format!("can't use the terminal: {error}");
        let mut settings: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut settings) } != 0 {
            return Err(explain(io::Error::last_os_error()));
        }
        let settings = SETTINGS.get_or_init(|| settings);
        let input = File::from(io::stdin().as_fd().try_clone_to_owned().map_err(explain)?);
        for (signal, handler) in [(libc::SIGWINCH, on_redraw as extern "C" fn(libc::c_int)), (libc::SIGCONT, on_redraw), (libc::SIGINT, on_stop), (libc::SIGTERM, on_stop), (libc::SIGHUP, on_stop)] {
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = handler as usize;
            let status = unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
            assert_eq!(status, 0, "sigaction({signal}) failed");
        }
        // What a panic says would be lost with the alternate screen.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            restore();
            hook(panic);
        }));
        let mut quiet = *settings;
        quiet.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
        // Ctrl-S doesn't stop the output.
        quiet.c_iflag &= !libc::IXON;
        // A read gives each key as soon as it is pressed.
        quiet.c_cc[libc::VMIN] = 1;
        quiet.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) } != 0 {
            return Err(explain(io::Error::last_os_error()));
        }
        let terminal = Terminal { input, decoder: Decoder::default() };
        terminal.write(BEGIN)?;
        Ok(terminal)
    }

    /// The width and height in characters.
    pub fn size(&self) -> (usize, usize) {
        let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        // One behind a serial line may not know its size.
        if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut size) } != 0 || size.ws_col == 0 || size.ws_row == 0 {
            return (80, 24);
        }
        (usize::from(size.ws_col), usize::from(size.ws_row))
    }

    pub fn abilities(&self) -> Abilities {
        self.decoder.abilities
    }

    /// Whether everything has to be drawn again. If so, this also asks the terminal again what it can
    /// show, because its font may have changed too.
    pub fn is_lost(&self) -> Result<bool, String> {
        let is_lost = REDRAW.swap(false, Ordering::Relaxed);
        if is_lost {
            self.write(QUESTIONS)?;
        }
        Ok(is_lost)
    }

    pub fn write(&self, text: &str) -> Result<(), String> {
        let mut stdout = io::stdout().lock();
        stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush()).map_err(|error| format!("can't write to the terminal: {error}"))
    }

    /// Wait up to `patience` milliseconds for the terminal to send something. Returns all inputs that are
    /// there, or None if the program should end, because a signal asked it to or the terminal is gone.
    /// Fewer inputs can come back than were waited for: an answer of the terminal is none.
    pub fn inputs(&mut self, patience: i32) -> Option<Vec<Input>> {
        let mut inputs = Vec::new();
        let mut patience = patience;
        loop {
            // A terminal sends an escape sequence all at once, so an ESC that nothing follows within a moment
            // was the Esc key.
            let is_begun = matches!(self.decoder.escape, Escape::Begun | Escape::Ss3);
            let mut ready = libc::pollfd { fd: self.input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let status = unsafe { libc::poll(&mut ready, 1, if is_begun { patience.clamp(50, 100) } else { patience }) };
            if STOP.load(Ordering::Relaxed) {
                return None;
            }
            if status <= 0 {
                if status == 0 && is_begun {
                    self.decoder.escape = Escape::Outside;
                }
                return Some(inputs);
            }
            let mut bytes = [0u8; 4096];
            match self.input.read(&mut bytes) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                // A read that gives nothing, or fails for good, means that the terminal has hung up.
                Ok(0) | Err(_) => return None,
                Ok(count) => {
                    let before = self.abilities();
                    inputs.extend(bytes[..count].iter().filter_map(|&byte| self.decoder.take(byte)));
                    let after = self.abilities();
                    if after.precise_mouse && after.character.is_some() && !(before.precise_mouse && before.character.is_some()) {
                        self.write("\x1b[?1016h").ok()?;
                    }
                }
            }
            // The rest of what was already sent.
            patience = 0;
        }
    }
}

/// Give the terminal back as it was before `Terminal::take`.
fn restore() {
    let _ = io::stdout().write_all(END.as_bytes());
    let _ = io::stdout().flush();
    if let Some(settings) = SETTINGS.get() {
        // With FLUSH, what the terminal has sent and we haven't read isn't left to the shell.
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, settings) };
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(decoder: &mut Decoder, text: &str) -> Vec<Input> {
        text.bytes().filter_map(|byte| decoder.take(byte)).collect()
    }

    #[test]
    fn keys_are_told_from_the_bytes_of_escape_sequences() {
        let mut decoder = Decoder::default();
        let inputs = decode(&mut decoder, "q\x1b[A\x1bOB<\x1b[1;5C\x1b[D\x1b[H\x1b[1~\x1b[5~\x1b[6~\x1b[200~\u{e9}+");
        let special = Input::Special;
        assert_eq!(inputs, [Input::Key('q'), special(Special::Up), special(Special::Down), Input::Key('<'), special(Special::Right), special(Special::Left), special(Special::Home), special(Special::Home), special(Special::PageUp), special(Special::PageDown), Input::Key('+')]);
    }

    #[test]
    fn no_bytes_make_the_decoder_panic() {
        let mut decoder = Decoder::default();
        assert_eq!(decode(&mut decoder, "\x1bO<\x1bO?\x1b[<\u{e9}M\x1b[?c\x1b[t"), []);
        // Each byte that means something in a sequence, in every order.
        let bytes = b"\x1b[O<?;1066tcySMmA~\xc3\xa9";
        let mut random = 1u32;
        for _ in 0..100_000 {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            decoder.take(bytes[(random >> 16) as usize % bytes.len()]);
        }
    }

    #[test]
    fn the_terminal_tells_what_it_can_show() {
        let mut decoder = Decoder::default();
        // As xterm answers.
        assert_eq!(decode(&mut decoder, "\x1b[?63;1;2;4;6c\x1b[6;20;10t\x1b[?2;0;1000;800S\x1b[?1;0;256S\x1b[?1016;2$y"), []);
        assert_eq!(decoder.abilities, Abilities { sixels: true, character: Some((10, 20)), limit: Some((1000, 800)), colors: Some(256), precise_mouse: true });
        // Neither sixels nor any other answer.
        let mut decoder = Decoder::default();
        assert_eq!(decode(&mut decoder, "\x1b[?62;22c\x1b[?1016;0$y\x1b[?2;3;0S"), []);
        assert_eq!(decoder.abilities, Abilities::default());
    }

    #[test]
    fn the_mouse_is_where_it_is() {
        let mut decoder = Decoder::default();
        assert_eq!(decode(&mut decoder, "\x1b[<0;11;6M\x1b[<32;12;6M\x1b[<0;12;6m\x1b[<64;1;1M\x1b[<2;1;1M"), [Input::Mouse(Button::Press, 10.5, 5.5), Input::Mouse(Button::Drag, 11.5, 5.5), Input::Mouse(Button::Release, 11.5, 5.5), Input::Mouse(Button::WheelUp, 0.5, 0.5)]);
        decode(&mut decoder, "\x1b[6;20;10t\x1b[?1016;2$y");
        assert_eq!(decode(&mut decoder, "\x1b[<0;101;61M"), [Input::Mouse(Button::Press, 10.05, 3.025)]);
    }
}
