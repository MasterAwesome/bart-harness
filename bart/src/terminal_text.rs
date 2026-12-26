use std::{
    fmt,
    io::{self, IsTerminal, Write as _},
};

pub(crate) use bart_core::host::Display;
#[cfg(feature = "tui")]
pub(crate) use bart_core::host::{
    TextMode, plain_lines, printable_ascii, safe_text, unsafe_character,
};

#[cfg(feature = "tui")]
pub(crate) use interactive::{install_sink, line_ready, line_shown, pending_line, remove_sink};

pub(crate) fn stdout_line(args: fmt::Arguments<'_>) {
    line(args, true);
}

pub(crate) fn stderr_line(args: fmt::Arguments<'_>) {
    line(args, false);
}

fn line(args: fmt::Arguments<'_>, stdout: bool) {
    let text = args.to_string();
    #[cfg(feature = "tui")]
    let Err(text) = interactive::enqueue(text) else {
        return;
    };
    if stdout {
        let mut output = io::stdout().lock();
        write_line(&mut output, text);
        let _ = output.flush();
    } else {
        write_line(&mut io::stderr().lock(), text);
    }
}

fn write_line(output: &mut (impl io::Write + IsTerminal), mut text: String) {
    text.push('\n');
    Display::new(output.is_terminal()).push(&text, |text| {
        let _ = output.write_all(text.as_bytes());
    });
}

#[cfg(feature = "tui")]
mod interactive {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };
    use tokio::sync::Notify;

    type Lines = VecDeque<Arc<String>>;
    static LINES: Mutex<Option<Lines>> = Mutex::new(None);
    static LINE_READY: Notify = Notify::const_new();

    fn queue() -> std::sync::MutexGuard<'static, Option<Lines>> {
        LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn install_sink() {
        *queue() = Some(VecDeque::new());
    }

    pub(super) fn enqueue(text: String) -> Result<(), String> {
        let mut sink = queue();
        let Some(lines) = sink.as_mut() else {
            return Err(text);
        };
        lines.push_back(Arc::new(text));
        drop(sink);
        LINE_READY.notify_one();
        Ok(())
    }

    pub(crate) fn remove_sink() {
        let mut stderr = std::io::stderr().lock();
        let pending = queue().take();
        if let Some(lines) = pending {
            for line in lines {
                super::write_line(&mut stderr, Arc::unwrap_or_clone(line));
            }
        }
    }

    pub(crate) async fn line_ready() {
        LINE_READY.notified().await;
    }

    pub(crate) fn pending_line() -> Option<Arc<String>> {
        queue().as_ref()?.front().cloned()
    }

    pub(crate) fn line_shown(shown: &Arc<String>) {
        let more = {
            let mut sink = queue();
            let Some(lines) = sink.as_mut() else { return };
            let _ = lines.pop_front_if(|line| Arc::ptr_eq(line, shown));
            !lines.is_empty()
        };
        if more {
            LINE_READY.notify_one();
        }
    }
}
