mod xml;

pub mod agent;
pub mod approval;
pub mod auth;
mod child;
pub mod choice;
pub mod confinement;
mod conversation;
mod detail_excerpt;
mod diagnostics;
pub mod history;
mod http_body;
mod http_client;
pub mod mcp;
mod persist;
pub mod preferences;
pub mod provider;
mod random;
pub mod record;
pub mod runtime;
pub mod session;
mod shell_quote;
mod supervise;
mod terminal_text;
pub mod tool;

pub use persist::ReplaceError;
pub use runtime::Runtime;

pub mod host {
    pub use crate::shell_quote::quote;
    pub use crate::supervise::{detached_via, dispatch};
    pub use crate::terminal_text::{
        Display, TextMode, plain_lines, printable_ascii, safe_text, unsafe_character,
    };
    pub mod excerpt {
        pub use crate::detail_excerpt::{CODE_BYTES, OUTPUT_BYTES, head, tail};
    }
}

fn ready_flush() -> futures_util::future::BoxFuture<'static, ()> {
    Box::pin(std::future::poll_fn(|_| std::task::Poll::Ready(())))
}
