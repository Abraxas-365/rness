//! The terminal side of `rness auth login`.

use std::io::{IsTerminal as _, Write as _};

use rness_providers::auth::flow::{LoginEvent, LoginIo, Prompt};
use rness_providers::auth::{AuthError, TokensError};
use tokio::io::{AsyncBufReadExt as _, BufReader, Lines, Stdin};

/// Prints events, opens the browser, and reads answers from standard input.
pub struct TerminalIo {
    input: tokio::sync::Mutex<Lines<BufReader<Stdin>>>,
}

impl Default for TerminalIo {
    fn default() -> Self {
        Self {
            input: tokio::sync::Mutex::new(BufReader::new(tokio::io::stdin()).lines()),
        }
    }
}

#[async_trait::async_trait]
impl LoginIo for TerminalIo {
    fn notify(&self, event: LoginEvent<'_>) {
        match event {
            LoginEvent::OpenUrl { url } => {
                println!("If the browser didn't open, visit:\n\n  {url}\n");
                println!("Waiting for authentication…");
                let _ = open::that_detached(url);
            }
            LoginEvent::ShowUrl { url } => {
                println!("Open this address in any browser and sign in:\n\n  {url}\n");
            }
            LoginEvent::DeviceCode { url, code } => {
                println!("\nOpen {url} and enter the code:\n\n  {code}\n");
                println!("Waiting for authorization…");
                let _ = open::that_detached(url);
            }
        }
    }

    async fn prompt(&self, prompt: Prompt<'_>) -> Result<Option<String>, AuthError> {
        if let Some(why) = prompt.error {
            // A person at a terminal gets another try; a relay (stdin not a
            // terminal) a failure naming why.
            if !std::io::stdin().is_terminal() {
                return Err(AuthError::OAuth(why.into()));
            }
            println!("{why}");
        }
        match prompt.choices {
            [] => print!("{} > ", prompt.message),
            choices => print!("{} [{}] > ", prompt.message, choices.join(", ")),
        }
        let _ = std::io::stdout().flush();
        let line = self.input.lock().await.next_line().await;
        Ok(line.map_err(TokensError::Io)?)
    }
}
