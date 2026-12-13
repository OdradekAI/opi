use std::future::pending;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use opi_ai::auth::{BoxAuthFuture, LoginPresenter, OAuthLoginMethod};
use opi_ai::provider::{ProviderError, ProviderErrorSummary};
use tokio::io::{AsyncBufReadExt, BufReader, Stdin};
use tokio_util::sync::CancellationToken;

pub(super) fn write_stdout(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

pub(super) fn number_prompt(count: usize) -> String {
    format!("Enter number (1-{count}): ")
}

pub(super) fn selected<'a, T>(answer: &str, options: &'a [T]) -> Option<&'a T> {
    // Pi accepts the base-10 prefix of a choice, including an optional plus.
    let answer = answer
        .trim_start_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{0085}'));
    let answer = answer.strip_prefix('+').unwrap_or(answer);
    let prefix = answer.split(|c: char| !c.is_ascii_digit()).next()?;
    let index = prefix.parse::<usize>().ok()?.checked_sub(1)?;
    options.get(index)
}

struct Lines {
    stdin: BufReader<Stdin>,
    skip_lf: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LoginMode {
    Manual,
    Browser,
    Headless,
}

fn web_url(target: &str) -> Option<url::Url> {
    let url = url::Url::parse(target).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn open_browser(url: &url::Url) {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        // Use the invocation's PATH before Windows' fallback search, like Pi.
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command.creation_flags(CREATE_NO_WINDOW);
        command
    };
    #[cfg(unix)]
    let mut command = {
        use std::os::unix::process::CommandExt;

        let launcher = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut command = Command::new(launcher);
        command.process_group(0);
        command
    };

    if let Ok(directory) = std::env::current_dir()
        && let Some(root) = directory.ancestors().last()
    {
        command.current_dir(root);
    }
    // Never invoke a shell or let the browser inherit the login terminal.
    // The printed URL remains available when the launcher fails.
    if let Ok(mut child) = command
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = child.wait();
        });
    }
}

impl Lines {
    async fn next(&mut self) -> io::Result<Option<String>> {
        let mut line = Vec::new();
        loop {
            let bytes = self.stdin.fill_buf().await?;
            if bytes.is_empty() {
                // Readline does not deliver an unterminated answer to question().
                return Ok(None);
            }
            if std::mem::take(&mut self.skip_lf) && bytes[0] == b'\n' {
                self.stdin.consume(1);
                continue;
            }
            if let Some(end) = bytes.iter().position(|byte| matches!(byte, b'\r' | b'\n')) {
                line.extend_from_slice(&bytes[..end]);
                self.skip_lf = bytes[end] == b'\r';
                self.stdin.consume(end + 1);
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            line.extend_from_slice(bytes);
            let count = bytes.len();
            self.stdin.consume(count);
        }
    }
}

pub(super) struct Terminal {
    input: tokio::sync::Mutex<Lines>,
    cancellation: CancellationToken,
}

impl Terminal {
    pub(super) fn new(cancellation: CancellationToken) -> Self {
        Self {
            input: tokio::sync::Mutex::new(Lines {
                stdin: BufReader::new(tokio::io::stdin()),
                skip_lf: false,
            }),
            cancellation,
        }
    }

    pub(super) async fn question(&self, prompt: &str) -> io::Result<Option<String>> {
        let mut input = self.input.lock().await;
        write_stdout(prompt)?;
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(io::ErrorKind::Interrupted.into()),
            line = input.next() => line,
        }
    }

    pub(super) fn presenter<'a>(&'a self, id: &'a str, mode: LoginMode) -> Presenter<'a> {
        Presenter {
            terminal: self,
            id,
            mode,
            browser: Mutex::new(None),
            input_closed: AtomicBool::new(false),
            kimi_failure: Mutex::new(None),
        }
    }
}

struct BrowserPrompt {
    instructions: &'static str,
    question: &'static str,
    placeholder: String,
    copy_code: bool,
}

impl BrowserPrompt {
    fn from_url(id: &str, url: &str) -> Option<Self> {
        const CODE_OR_REDIRECT: &str =
            "Complete login in your browser, or paste the authorization code / redirect URL here:";
        const OTHER_MACHINE: &str = "Complete login in your browser. If the browser is on another machine, paste the final redirect URL here.";

        let url = url::Url::parse(url).ok()?;
        let key = if id == "openrouter" {
            "callback_url"
        } else {
            "redirect_uri"
        };
        let (_, redirect) = url.query_pairs().find(|(name, _)| name == key)?;
        let copy_code = id == "anthropic" && redirect.starts_with("https://");
        let (instructions, question) = match id {
            "anthropic" if copy_code => (
                "Complete login in your browser, then copy the code Anthropic shows and paste it here.",
                "Paste the code Anthropic shows after you sign in:",
            ),
            "anthropic" => (OTHER_MACHINE, CODE_OR_REDIRECT),
            "openai" => (
                "Complete sign-in in your browser. If the callback does not complete, paste the final redirect URL here.",
                "Complete login in your browser, or paste the final redirect URL here:",
            ),
            "openai-codex" => (
                "A browser window should open. Complete login to finish.",
                CODE_OR_REDIRECT,
            ),
            "openrouter" => (
                "Complete sign-in in your browser. If the browser is on another machine, paste the final redirect URL here.",
                "Complete sign-in in your browser, or paste the authorization code / redirect URL here:",
            ),
            "radius" => ("Continue in your browser.", ""),
            _ => return None,
        };
        let placeholder = if copy_code {
            "code#state".to_owned()
        } else {
            redirect.into_owned()
        };
        Some(Self {
            instructions,
            question,
            placeholder,
            copy_code,
        })
    }
}

pub(super) struct Presenter<'a> {
    terminal: &'a Terminal,
    id: &'a str,
    mode: LoginMode,
    browser: Mutex<Option<BrowserPrompt>>,
    input_closed: AtomicBool,
    kimi_failure: Mutex<Option<&'static str>>,
}

impl Presenter<'_> {
    fn show_url(&self, target: &str) -> String {
        if self.mode == LoginMode::Manual {
            return target.to_owned();
        }
        let Some(url) = web_url(target) else {
            return target.replace(char::is_control, "�");
        };
        url.into()
    }

    fn launch_browser(&self, target: &str) {
        if self.mode == LoginMode::Browser
            && let Some(url) = web_url(target)
        {
            open_browser(&url);
        }
    }

    pub(super) fn input_closed(&self) -> bool {
        self.input_closed.load(Ordering::Relaxed)
    }

    pub(super) fn error_message(&self, error: ProviderError) -> String {
        match error {
            ProviderError::Config(ref detail)
                if matches!(
                    detail.as_str(),
                    "Invalid selection"
                        | "Missing authorization code"
                        | "Invalid GitHub Enterprise URL/domain"
                        | "Paste the full callback URL from the browser"
                ) =>
            {
                detail.to_string()
            }
            ProviderError::CredentialRevoked { .. } if self.id == "kimi-coding" => self
                .kimi_failure
                .lock()
                .unwrap()
                .map_or_else(|| error.to_string(), str::to_owned),
            _ => error.to_string(),
        }
    }

    async fn require_answer(&self, prompt: &str) -> Result<String, ProviderError> {
        match self
            .terminal
            .question(prompt)
            .await
            .map_err(terminal_error)?
        {
            Some(answer) => Ok(answer),
            None => {
                self.input_closed.store(true, Ordering::Relaxed);
                Err(ProviderError::Cancelled)
            }
        }
    }
}

fn terminal_error(error: io::Error) -> ProviderError {
    ProviderError::Config(ProviderErrorSummary::sanitized(format!(
        "terminal I/O: {error}"
    )))
}

fn text_prompt(message: &str, placeholder: &str) -> String {
    if placeholder.is_empty() {
        format!("{message}: ")
    } else {
        format!("{message} ({placeholder}): ")
    }
}

impl LoginPresenter for Presenter<'_> {
    fn await_login_cancelled(&self) -> BoxAuthFuture<'_, Result<(), ProviderError>> {
        Box::pin(async {
            self.terminal.cancellation.cancelled().await;
            Ok(())
        })
    }

    fn select_login_method<'a>(
        &'a self,
        _: &'a str,
        methods: &'a [OAuthLoginMethod],
        default: OAuthLoginMethod,
    ) -> BoxAuthFuture<'a, Result<OAuthLoginMethod, ProviderError>> {
        Box::pin(async move {
            match (self.mode, methods) {
                (LoginMode::Browser, _) if methods.contains(&default) => return Ok(default),
                (LoginMode::Headless, [_, other]) => return Ok(*other),
                (LoginMode::Headless, [only]) => return Ok(*only),
                _ => {}
            }
            let title = match self.id {
                "anthropic" => "Select Anthropic login method:",
                "openai-codex" => "Select OpenAI Codex login method:",
                _ => "Sign in to Radius:",
            };
            write_stdout(&format!("\n{title}\n")).map_err(terminal_error)?;
            for (index, method) in methods.iter().enumerate() {
                let label = match (self.id, method) {
                    ("radius", OAuthLoginMethod::Browser) => "Sign in with browser (recommended)",
                    ("radius", OAuthLoginMethod::DeviceCode) => {
                        "Sign in with device code (when signing in from another device)"
                    }
                    (_, OAuthLoginMethod::Browser) => "Browser login (default)",
                    (_, OAuthLoginMethod::DeviceCode) => "Device code login (headless)",
                    (_, OAuthLoginMethod::CopyCode) => "Copy code login (headless)",
                };
                write_stdout(&format!("  {}. {label}\n", index + 1)).map_err(terminal_error)?;
            }
            let answer = self.require_answer(&number_prompt(methods.len())).await?;
            selected(&answer, methods).copied().ok_or_else(|| {
                ProviderError::Config(ProviderErrorSummary::sanitized("Invalid selection"))
            })
        })
    }

    fn present_auth_url<'a>(
        &'a self,
        url: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let browser = BrowserPrompt::from_url(self.id, url);
            if let Some(prompt) = &browser
                && self.id == "radius"
            {
                write_stdout(&format!(
                    "Listening for OAuth callback on {}\n",
                    prompt.placeholder
                ))
                .map_err(terminal_error)?;
            }
            let target = self.show_url(url);
            write_stdout(&format!("\nOpen this URL in your browser:\n{target}\n"))
                .map_err(terminal_error)?;
            if let Some(prompt) = &browser {
                write_stdout(&format!("{}\n", prompt.instructions)).map_err(terminal_error)?;
            }
            *self.browser.lock().unwrap() = browser;
            self.launch_browser(url);
            Ok(())
        })
    }

    fn present_device_code<'a>(
        &'a self,
        user_code: &'a str,
        verification_uri: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let target = self.show_url(verification_uri);
            write_stdout(&format!(
                "\nOpen this URL in your browser:\n{target}\nEnter code: {user_code}\n",
            ))
            .map_err(terminal_error)?;
            self.launch_browser(verification_uri);
            Ok(())
        })
    }

    fn await_manual_code(&self) -> BoxAuthFuture<'_, Result<String, ProviderError>> {
        Box::pin(async move {
            let (prompt, wait_for_browser) = self.browser.lock().unwrap().as_ref().map_or_else(
                || {
                    (
                        "Paste the authorization code or redirect URL: ".to_owned(),
                        true,
                    )
                },
                |browser| {
                    (
                        text_prompt(browser.question, &browser.placeholder),
                        !browser.copy_code,
                    )
                },
            );
            if !wait_for_browser {
                return self.require_answer(&prompt).await;
            }
            match self
                .terminal
                .question(&prompt)
                .await
                .map_err(terminal_error)?
            {
                Some(answer) => Ok(answer),
                // Closing the pipe still allows a browser callback to complete.
                None => pending().await,
            }
        })
    }

    fn prompt_text<'a>(
        &'a self,
        message: &'a str,
        placeholder: &'a str,
    ) -> BoxAuthFuture<'a, Result<String, ProviderError>> {
        Box::pin(async move {
            self.require_answer(&text_prompt(message, placeholder))
                .await
        })
    }

    fn notify_progress(&self, message: &str) {
        let _ = write_stdout(&format!("{message}\n"));
    }

    fn notify_success(&self) {}

    fn notify_failure(&self, reason: &str) {
        if self.id == "kimi-coding" {
            *self.kimi_failure.lock().unwrap() = match reason {
                "device authorization denied" => Some("Kimi Code login was denied."),
                "device code expired" => {
                    Some("Kimi Code device authorization expired. Please restart login.")
                }
                _ => None,
            };
        }
    }
}
