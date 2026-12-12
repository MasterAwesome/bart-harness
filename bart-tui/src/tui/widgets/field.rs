use crate::preferences::ContextWindow;
use termina::event::{KeyCode, KeyEvent};

#[derive(Default)]
pub(in crate::tui) struct Field {
    pub(in crate::tui) digits: String,
}
pub(in crate::tui) enum Outcome {
    Stay,
    Edited,
    Cancel,
    Save(ContextWindow),
    Invalid(String),
}
impl Field {
    pub(in crate::tui) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        let text = text.trim();
        let value = format!("{}{text}", self.digits);
        if text.is_empty()
            || value.len() > 20
            || !text.bytes().all(|b| b.is_ascii_digit())
            || value
                .parse::<u64>()
                .ok()
                .and_then(|n| ContextWindow::try_from(n).ok())
                .is_none()
        {
            return Err("paste refused: enter a valid context window");
        }
        self.digits = value;
        Ok(())
    }
    pub(in crate::tui) fn key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Escape => return Outcome::Cancel,
            KeyCode::Backspace if self.digits.pop().is_some() => return Outcome::Edited,
            KeyCode::Char(c) if c.is_ascii_digit() && self.digits.len() < 20 => {
                self.digits.push(c);
                return Outcome::Edited;
            }
            KeyCode::Enter => {
                return if self.digits.is_empty() {
                    Outcome::Invalid("enter the model's context window in tokens".into())
                } else {
                    match self
                        .digits
                        .parse::<u64>()
                        .map_err(|_| "enter an integer token count".to_owned())
                        .and_then(ContextWindow::try_from)
                    {
                        Ok(n) => Outcome::Save(n),
                        Err(e) => Outcome::Invalid(e),
                    }
                };
            }
            _ => {}
        }
        Outcome::Stay
    }
}
