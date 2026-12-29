use std::io::{BufRead, IsTerminal, Read, Write};

pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptInput {
    DefaultAccepted,
    Value(String),
    Eof,
}

pub fn ask(label: &str, default: Option<&str>) -> std::io::Result<String> {
    let stdin = std::io::stdin();
    let mut r = stdin.lock();
    let mut w = std::io::stderr();
    ask_with(&mut r, &mut w, label, default)
}

#[cfg(unix)]
pub fn ask_hidden(label: &str) -> std::io::Result<String> {
    use rustix::process::{Signal, getpid, kill_process};

    let raw = RawInput::new()?;
    let mut err = std::io::stderr();
    write!(err, "  {label} › ")?;
    err.flush()?;
    let typed = read_hidden(&mut std::io::stdin().lock());
    drop(raw);
    crate::output::write_stderr_line("");
    match typed? {
        Some(typed) => Ok(typed),
        None => {
            kill_process(getpid(), Signal::INT)?;
            Err(std::io::Error::other("interrupted"))
        }
    }
}

#[cfg(not(unix))]
pub fn ask_hidden(_label: &str) -> std::io::Result<String> {
    Err(std::io::Error::other(
        "cannot hide typing here — pass --token-stdin",
    ))
}

// None is Ctrl-C, which arrives as a byte while the terminal is in `RawInput`.
fn read_hidden<R: BufRead>(r: &mut R) -> std::io::Result<Option<String>> {
    const CTRL_C: u8 = 3;
    const CTRL_D: u8 = 4;
    const CTRL_U: u8 = 21;
    const BACKSPACE: [u8; 2] = [8, 127];

    let mut typed = Vec::new();
    for byte in r.bytes() {
        match byte? {
            CTRL_C => return Ok(None),
            CTRL_D | b'\r' | b'\n' => break,
            CTRL_U => typed.clear(),
            byte if BACKSPACE.contains(&byte) => {
                typed.pop();
            }
            byte => typed.push(byte),
        }
    }
    String::from_utf8(typed)
        .map(|typed| Some(typed.trim().to_string()))
        .map_err(|_| std::io::Error::other("the typed text is not valid UTF-8"))
}

// Echo is off, so a signal typed here must not end the process before Drop turns it on again.
#[cfg(unix)]
struct RawInput(rustix::termios::Termios);

#[cfg(unix)]
impl RawInput {
    fn new() -> std::io::Result<Self> {
        use rustix::termios::{
            LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr,
        };
        let before = tcgetattr(std::io::stdin())?;
        let mut raw = before.clone();
        raw.local_modes
            .remove(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG);
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(std::io::stdin(), OptionalActions::Flush, &raw)?;
        Ok(Self(before))
    }
}

#[cfg(unix)]
impl Drop for RawInput {
    fn drop(&mut self) {
        use rustix::termios::{OptionalActions, tcsetattr};
        let _ = tcsetattr(std::io::stdin(), OptionalActions::Now, &self.0);
    }
}

// Prompts go to stderr: stdout is the command's output, and a prompt in a
// pipe would corrupt it.
pub fn ask_with<R: BufRead, W: Write>(
    r: &mut R,
    w: &mut W,
    label: &str,
    default: Option<&str>,
) -> std::io::Result<String> {
    match ask_cancelable_with(r, w, label, default)? {
        PromptInput::DefaultAccepted => Ok(default.unwrap_or("").to_string()),
        PromptInput::Value(typed) => Ok(typed),
        PromptInput::Eof => {
            writeln!(w)?;
            Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "cancelled",
            ))
        }
    }
}

pub fn ask_cancelable_with<R: BufRead, W: Write>(
    r: &mut R,
    w: &mut W,
    label: &str,
    default: Option<&str>,
) -> std::io::Result<PromptInput> {
    match default {
        Some(d) => write!(w, "  {label}  [{}] › ", crate::terminal_safe(d))?,
        None => write!(w, "  {label} › ")?,
    }
    w.flush()?;
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(PromptInput::Eof);
    }
    let typed = line.trim();
    Ok(if typed.is_empty() {
        PromptInput::DefaultAccepted
    } else {
        PromptInput::Value(typed.to_string())
    })
}

pub fn confirm(question: &str) -> std::io::Result<bool> {
    let stdin = std::io::stdin();
    let mut r = stdin.lock();
    let mut w = std::io::stderr();
    confirm_with(&mut r, &mut w, question)
}

/// Anything but an explicit yes is a no, EOF included — this gate exists to
/// stop an irreversible-feeling action, so silence must not consent.
pub fn confirm_with<R: BufRead, W: Write>(
    r: &mut R,
    w: &mut W,
    question: &str,
) -> std::io::Result<bool> {
    write!(w, "  {question} [y/N] ")?;
    w.flush()?;
    let mut line = String::new();
    r.read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn confirmed(input: &str) -> bool {
        let mut r = Cursor::new(input.as_bytes().to_vec());
        let mut w: Vec<u8> = vec![];
        confirm_with(&mut r, &mut w, "go ahead?").unwrap()
    }

    #[test]
    fn a_hidden_line_can_be_edited_and_given_up() {
        let read = |typed: &str| read_hidden(&mut typed.as_bytes()).unwrap();
        assert_eq!(read("secret\nrest"), Some("secret".into()));
        assert_eq!(read("wrong\u{15}secrex\u{7f}t\r"), Some("secret".into()));
        assert_eq!(read("secret\u{4}"), Some("secret".into()));
        assert_eq!(read("sec\u{3}ret\n"), None);
    }

    #[test]
    fn confirm_accepts_y_and_yes() {
        assert!(confirmed("y\n"));
        assert!(confirmed("YES\n"));
    }

    #[test]
    fn confirm_defaults_to_no() {
        assert!(!confirmed("\n"));
        assert!(!confirmed(""));
        assert!(!confirmed("maybe\n"));
    }

    fn run(input: &str, label: &str, default: Option<&str>) -> (String, String) {
        let mut r = Cursor::new(input.as_bytes().to_vec());
        let mut w: Vec<u8> = vec![];
        let got = ask_with(&mut r, &mut w, label, default).unwrap();
        (got, String::from_utf8(w).unwrap())
    }

    #[test]
    fn empty_input_takes_the_default() {
        let (got, _) = run("\n", "path", Some("/tmp/x"));
        assert_eq!(got, "/tmp/x");
    }

    #[test]
    fn typed_input_wins_over_the_default() {
        let (got, _) = run("/other\n", "path", Some("/tmp/x"));
        assert_eq!(got, "/other");
    }

    #[test]
    fn input_is_trimmed() {
        let (got, _) = run("  /spaced  \n", "path", None);
        assert_eq!(got, "/spaced");
    }

    #[test]
    fn the_default_is_shown_in_the_label() {
        let (_, shown) = run("\n", "prefix", Some("JUG"));
        assert!(shown.contains("prefix"), "{shown}");
        assert!(shown.contains("JUG"), "{shown}");
    }

    #[test]
    fn no_default_and_no_input_yields_an_empty_string() {
        let (got, _) = run("\n", "path", None);
        assert_eq!(got, "");
    }

    #[test]
    fn eof_cancels_instead_of_taking_the_default() {
        let mut r = Cursor::new(Vec::<u8>::new());
        let mut w: Vec<u8> = vec![];
        let err = ask_with(&mut r, &mut w, "path", Some("/tmp/x")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(err.to_string(), "cancelled");

        let mut r = Cursor::new(Vec::<u8>::new());
        let mut w: Vec<u8> = vec![];
        let err = ask_with(&mut r, &mut w, "path", None).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(err.to_string(), "cancelled");
    }

    #[test]
    fn default_label_escapes_control_sequences() {
        let (_, shown) = run("\n", "state", Some("do\x1b[31ming"));
        assert!(!shown.contains('\x1b'), "{shown:?}");
        assert!(shown.contains("do\\u{001B}[31ming"), "{shown}");
    }

    #[test]
    fn cancelable_prompt_distinguishes_enter_value_and_eof() {
        let mut output = Vec::new();
        assert_eq!(
            ask_cancelable_with(
                &mut Cursor::new("\n".as_bytes()),
                &mut output,
                "title",
                Some("default")
            )
            .unwrap(),
            PromptInput::DefaultAccepted
        );
        assert_eq!(
            ask_cancelable_with(
                &mut Cursor::new("typed\n".as_bytes()),
                &mut output,
                "title",
                Some("default")
            )
            .unwrap(),
            PromptInput::Value("typed".into())
        );
        assert_eq!(
            ask_cancelable_with(
                &mut Cursor::new(Vec::<u8>::new()),
                &mut output,
                "title",
                Some("default")
            )
            .unwrap(),
            PromptInput::Eof
        );
    }
}
