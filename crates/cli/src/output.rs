use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::{self, Write};

#[derive(Default)]
struct CaptureBuffers {
    stdout: String,
    stderr: String,
}

thread_local! {
    static CAPTURE: RefCell<Option<CaptureBuffers>> = const { RefCell::new(None) };
}

pub(crate) fn with_capture<T>(f: impl FnOnce() -> T) -> (T, String, String) {
    let prev = CAPTURE.with(|cell| cell.replace(Some(CaptureBuffers::default())));
    struct Reset(Option<CaptureBuffers>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            let _ = CAPTURE.try_with(|cell| cell.replace(prev));
        }
    }
    let mut guard = Reset(prev);
    let value = f();
    let captured = CAPTURE
        .with(|cell| cell.replace(guard.0.take()))
        .unwrap_or_default();
    std::mem::forget(guard);
    (value, captured.stdout, captured.stderr)
}

pub(crate) fn write_stdout(text: &str) -> io::Result<()> {
    let captured = CAPTURE.with(|cell| {
        if let Some(bufs) = cell.borrow_mut().as_mut() {
            bufs.stdout.push_str(text);
            true
        } else {
            false
        }
    });
    if captured {
        return Ok(());
    }
    write_stdout_to(&mut io::stdout().lock(), text)
}

pub(crate) fn write_stdout_to<W: Write>(out: &mut W, text: &str) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e),
    }
}

pub(crate) fn write_stdout_line(line: &str) -> io::Result<()> {
    let captured = CAPTURE.with(|cell| {
        if let Some(bufs) = cell.borrow_mut().as_mut() {
            bufs.stdout.push_str(line);
            bufs.stdout.push('\n');
            true
        } else {
            false
        }
    });
    if captured {
        return Ok(());
    }
    write_stdout_line_to(&mut io::stdout().lock(), line)
}

pub(crate) fn write_stdout_line_to<W: Write>(out: &mut W, line: &str) -> io::Result<()> {
    let res = out
        .write_all(line.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush());
    match res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e),
    }
}

pub(crate) fn write_stderr_line(line: &str) {
    let captured = CAPTURE.with(|cell| {
        if let Some(bufs) = cell.borrow_mut().as_mut() {
            bufs.stderr.push_str(line);
            bufs.stderr.push('\n');
            true
        } else {
            false
        }
    });
    if captured {
        return;
    }
    let mut err = io::stderr().lock();
    let _ = err
        .write_all(line.as_bytes())
        .and_then(|()| err.write_all(b"\n"))
        .and_then(|()| err.flush());
}

pub(crate) fn write_stderr_lines(lines: &[String]) {
    for line in lines {
        write_stderr_line(line);
    }
}

pub(crate) fn push_line(buf: &mut String, args: std::fmt::Arguments<'_>) {
    let _ = buf.write_fmt(args);
    buf.push('\n');
}

pub(crate) const SAVED: Option<&str> = Some("the change was saved");

pub(crate) fn stdout_write_error(
    err: io::Error,
    saved_notice: Option<&str>,
) -> Box<dyn std::error::Error> {
    match saved_notice {
        Some(notice) => format!("{notice}, but writing output failed: {err}").into(),
        None => format!("writing output failed: {err}").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingWriter {
        kind: io::ErrorKind,
        fail_on_flush: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_on_flush {
                Ok(buf.len())
            } else {
                Err(io::Error::new(self.kind, "boom"))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_on_flush {
                Err(io::Error::new(self.kind, "flush boom"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn broken_pipe_is_ignored_on_write_and_flush() {
        let mut on_write = FailingWriter {
            kind: io::ErrorKind::BrokenPipe,
            fail_on_flush: false,
        };
        assert!(write_stdout_to(&mut on_write, "hello\n").is_ok());
        assert!(write_stdout_line_to(&mut on_write, "hello").is_ok());

        let mut on_flush = FailingWriter {
            kind: io::ErrorKind::BrokenPipe,
            fail_on_flush: true,
        };
        assert!(write_stdout_to(&mut on_flush, "hello\n").is_ok());
        assert!(write_stdout_line_to(&mut on_flush, "hello").is_ok());
    }

    #[test]
    fn empty_write_skips_writer_and_flush() {
        let mut on_write = FailingWriter {
            kind: io::ErrorKind::StorageFull,
            fail_on_flush: false,
        };
        assert!(write_stdout_to(&mut on_write, "").is_ok());

        let mut on_flush = FailingWriter {
            kind: io::ErrorKind::StorageFull,
            fail_on_flush: true,
        };
        assert!(write_stdout_to(&mut on_flush, "").is_ok());
    }

    #[test]
    fn non_pipe_write_error_is_returned() {
        for fail_on_flush in [false, true] {
            let mut writer = FailingWriter {
                kind: io::ErrorKind::StorageFull,
                fail_on_flush,
            };
            let err = write_stdout_to(&mut writer, "hello\n").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::StorageFull);

            let err = write_stdout_line_to(&mut writer, "hello").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        }
    }

    #[test]
    fn stdout_write_error_notes_when_change_was_saved() {
        let err = stdout_write_error(
            io::Error::new(io::ErrorKind::StorageFull, "disk full"),
            SAVED,
        );
        assert!(err.to_string().contains("the change was saved"));
        assert!(err.to_string().contains("disk full"));

        let err = stdout_write_error(
            io::Error::new(io::ErrorKind::StorageFull, "disk full"),
            None,
        );
        assert!(err.to_string().starts_with("writing output failed:"));
    }
}
