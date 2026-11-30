use std::io::{self, BufRead};

pub const DEFAULT_MODEL: &str = "opencode-go/glm-5.3";
pub const DEFAULT_WEB_PORT: u16 = 7420;
pub const AUTH_USAGE: &str =
    "usage: parrot auth login <provider> [--api-key-stdin] [--device] [--s3-stdin]";
pub const S3_USAGE: &str = "usage: parrot auth login image_upload --s3-stdin";
pub const SERVE_USAGE: &str = "usage: parrot serve [--no-sandbox] [--listen unix:/path|http://host:port|https://host:port] [--token-file <path>] [--tls-cert-file <path> --tls-key-file <path>] [--unsafe-allow-external]";
pub const WEB_USAGE: &str = "usage: parrot web [--port <n>] [--no-sandbox]";
pub const ACP_USAGE: &str = "usage: parrot acp";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Help,
    Version,
    Runtime(Box<RuntimeCommand>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeCommand {
    Authenticate(AuthOptions),
    Models,
    Sessions,
    Chat(ChatOptions),
    Serve(ServeOptions),
    Acp,
    Web { port: u16, no_sandbox: bool },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsageError {
    pub message: String,
    pub unknown_command: bool,
}
impl UsageError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unknown_command: false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthOptions {
    pub provider: String,
    pub input: AuthInputKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthInputKind {
    ApiKeyStdin,
    S3Stdin,
    OAuth { device: bool },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthInput {
    ApiKey(String),
    S3 {
        access_key: String,
        secret_key: String,
    },
    OAuth {
        device: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChatSessionStart {
    ResumeLatest,
    Fresh,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatOptions {
    pub session_start: ChatSessionStart,
    pub session_root: String,
    pub model: String,
    pub model_overridden: bool,
    pub variant: Option<String>,
    pub mode: String,
    pub connect: String,
    pub token_file: String,
    pub basic: bool,
    pub no_sandbox: bool,
    pub take_over: bool,
    pub prompt: String,
    pub jsonl_log: String,
    pub output_schema: String,
    pub output_schema_file: String,
    pub jsonl_input: bool,
}
impl Default for ChatOptions {
    fn default() -> Self {
        Self {
            session_start: ChatSessionStart::ResumeLatest,
            session_root: String::new(),
            model: DEFAULT_MODEL.into(),
            model_overridden: false,
            variant: None,
            mode: String::new(),
            connect: String::new(),
            token_file: String::new(),
            basic: false,
            no_sandbox: false,
            take_over: false,
            prompt: String::new(),
            jsonl_log: String::new(),
            output_schema: String::new(),
            output_schema_file: String::new(),
            jsonl_input: false,
        }
    }
}
impl ChatOptions {
    /// Saved settings affect fresh sessions only. Existing sessions retain the
    /// model and mode returned by LocalChatStartup.
    pub fn apply_configuration(&mut self, saved_model: &str, default_mode: &str) {
        if !self.model_overridden && !saved_model.is_empty() {
            self.model = saved_model.into();
        }
        if self.mode.is_empty() {
            self.mode = default_mode.into();
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServeOptions {
    /// None selects the ordinary application's control/parrot.sock.
    pub listen: Option<String>,
    pub token_file: String,
    pub tls_cert_file: String,
    pub tls_key_file: String,
    pub unsafe_allow_external: bool,
    pub no_sandbox: bool,
}

pub fn parse(arguments: &[String]) -> Result<Command, UsageError> {
    let command = arguments.first().map_or("chat", String::as_str);
    let runtime = match command {
        "help" | "--help" | "-h" => return Ok(Command::Help),
        "version" | "--version" => return Ok(Command::Version),
        "auth" => RuntimeCommand::Authenticate(parse_auth(arguments)?),
        "models" => RuntimeCommand::Models,
        "sessions" => RuntimeCommand::Sessions,
        "chat" => RuntimeCommand::Chat(parse_chat(arguments)?),
        "--no-sandbox" => {
            let mut chat_arguments = vec!["chat".to_owned()];
            chat_arguments.extend_from_slice(arguments);
            RuntimeCommand::Chat(parse_chat(&chat_arguments)?)
        }
        "serve" => RuntimeCommand::Serve(parse_serve(arguments)?),
        "acp" => {
            if arguments.len() > 1 {
                return Err(UsageError::usage(ACP_USAGE));
            }
            RuntimeCommand::Acp
        }
        "web" => {
            let mut port = DEFAULT_WEB_PORT;
            let mut no_sandbox = false;
            let mut index = 1;
            while index < arguments.len() {
                if arguments[index] == "--no-sandbox" {
                    no_sandbox = true;
                    index += 1;
                    continue;
                }
                if arguments[index] != "--port" {
                    return Err(UsageError::usage(WEB_USAGE));
                }
                let value = arguments
                    .get(index + 1)
                    .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|value| value.parse::<u16>().ok())
                    .ok_or_else(|| UsageError::usage(WEB_USAGE))?;
                port = value;
                index += 2;
            }
            RuntimeCommand::Web { port, no_sandbox }
        }
        _ => {
            return Err(UsageError {
                message: format!("parrot: unknown command \"{command}\""),
                unknown_command: true,
            });
        }
    };
    Ok(Command::Runtime(Box::new(runtime)))
}

fn parse_auth(arguments: &[String]) -> Result<AuthOptions, UsageError> {
    if arguments.len() < 3 || arguments[1] != "login" {
        return Err(UsageError::usage(AUTH_USAGE));
    }
    let provider = &arguments[2];
    let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
    let input = if has("--s3-stdin") {
        if provider != "image_upload" || arguments.len() != 4 {
            return Err(UsageError::usage(S3_USAGE));
        }
        AuthInputKind::S3Stdin
    } else if provider == "image_upload" {
        return Err(UsageError::usage(S3_USAGE));
    } else if has("--api-key-stdin") {
        AuthInputKind::ApiKeyStdin
    } else if provider == "chatgpt" {
        AuthInputKind::OAuth {
            device: has("--device"),
        }
    } else {
        return Err(UsageError::usage(format!(
            "parrot: {provider} needs a key: parrot auth login {provider} --api-key-stdin"
        )));
    };
    Ok(AuthOptions {
        provider: provider.clone(),
        input,
    })
}

fn parse_chat(arguments: &[String]) -> Result<ChatOptions, UsageError> {
    let mut options = ChatOptions::default();
    let mut words = Vec::new();
    let mut index = 1;
    while index < arguments.len() {
        let argument = &arguments[index];
        let next = arguments.get(index + 1);
        match (argument.as_str(), next) {
            ("--model", Some(value)) => {
                options.model = value.clone();
                options.model_overridden = true;
                index += 1;
            }
            ("--variant", Some(value)) if !value.starts_with("--") => {
                options.variant = Some(value.clone());
                index += 1;
            }
            ("--variant", _) => {
                return Err(UsageError::usage("usage: parrot chat --variant <name>"));
            }
            ("--mode", Some(value)) => {
                options.mode = value.clone();
                index += 1;
            }
            ("--connect", Some(value)) => {
                options.connect = value.clone();
                index += 1;
            }
            ("--token-file", Some(value)) => {
                options.token_file = value.clone();
                index += 1;
            }
            ("--session-root", Some(value)) if !value.is_empty() && !value.starts_with("--") => {
                options.session_root = value.clone();
                index += 1;
            }
            ("--session-root", _) => {
                return Err(UsageError::usage(
                    "usage: parrot chat --session-root <path>",
                ));
            }
            ("--new-session", _) => options.session_start = ChatSessionStart::Fresh,
            ("--basic", _) => options.basic = true,
            ("--no-sandbox", _) => options.no_sandbox = true,
            ("--take-over", _) => options.take_over = true,
            ("--jsonl", Some(value)) => {
                options.jsonl_log = value.clone();
                index += 1;
            }
            ("--jsonl", _) => {
                return Err(UsageError::usage("usage: parrot chat --jsonl <file>"));
            }
            ("--json-schema", Some(_value)) if !options.output_schema_file.is_empty() => {
                return Err(UsageError::usage(
                    "usage: --json-schema and --json-schema-file are mutually exclusive",
                ));
            }
            ("--json-schema", Some(value)) => {
                options.output_schema = value.clone();
                index += 1;
            }
            ("--json-schema", _) => {
                return Err(UsageError::usage("usage: parrot chat --json-schema <json>"));
            }
            ("--json-schema-file", Some(_value)) if !options.output_schema.is_empty() => {
                return Err(UsageError::usage(
                    "usage: --json-schema and --json-schema-file are mutually exclusive",
                ));
            }
            ("--json-schema-file", Some(value)) => {
                options.output_schema_file = value.clone();
                index += 1;
            }
            ("--json-schema-file", _) => {
                return Err(UsageError::usage(
                    "usage: parrot chat --json-schema-file <path>",
                ));
            }
            ("--jsonl-input", _) => options.jsonl_input = true,
            _ => words.push(argument.clone()),
        }
        index += 1;
    }
    if options.no_sandbox && !options.connect.is_empty() {
        return Err(UsageError::usage(
            "--no-sandbox cannot be used with --connect; restart the owning host with --no-sandbox instead",
        ));
    }
    if !options.session_root.is_empty() && !options.connect.is_empty() {
        return Err(UsageError::usage(
            "--session-root cannot be used with --connect; it selects a local session directory",
        ));
    }
    options.prompt = words.join(" ");
    Ok(options)
}

fn parse_serve(arguments: &[String]) -> Result<ServeOptions, UsageError> {
    let mut options = ServeOptions::default();
    let mut index = 1;
    while index < arguments.len() {
        match (arguments[index].as_str(), arguments.get(index + 1)) {
            ("--listen", Some(value)) => {
                options.listen = Some(value.clone());
                index += 1;
            }
            ("--token-file", Some(value)) => {
                options.token_file = value.clone();
                index += 1;
            }
            ("--tls-cert-file", Some(value)) if !value.is_empty() && !value.starts_with("--") => {
                options.tls_cert_file = value.clone();
                index += 1;
            }
            ("--tls-key-file", Some(value)) if !value.is_empty() && !value.starts_with("--") => {
                options.tls_key_file = value.clone();
                index += 1;
            }
            ("--unsafe-allow-external", _) => options.unsafe_allow_external = true,
            ("--no-sandbox", _) => options.no_sandbox = true,
            _ => return Err(UsageError::usage(SERVE_USAGE)),
        }
        index += 1;
    }
    Ok(options)
}

/// Reads only explicitly selected stdin auth data. Persistence/OAuth is supplied
/// by the real authentication owner; this component never starts a browser.
pub fn read_auth_input(
    options: &AuthOptions,
    input: &mut dyn BufRead,
) -> io::Result<Result<AuthInput, UsageError>> {
    Ok(match options.input {
        AuthInputKind::OAuth { device } => Ok(AuthInput::OAuth { device }),
        AuthInputKind::ApiKeyStdin => {
            let mut key = String::new();
            input.read_to_string(&mut key)?;
            let key = key.trim();
            if key.is_empty() {
                Err(UsageError::usage("parrot: no key on stdin"))
            } else {
                Ok(AuthInput::ApiKey(key.into()))
            }
        }
        AuthInputKind::S3Stdin => {
            let mut text = String::new();
            input.read_to_string(&mut text)?;
            let (access, rest) = take_line(&text);
            let (secret, remainder) = take_line(rest);
            if access.trim().is_empty() || secret.trim().is_empty() || !remainder.trim().is_empty()
            {
                Err(UsageError::usage(
                    "parrot: expected an access key and secret key on two stdin lines",
                ))
            } else {
                Ok(AuthInput::S3 {
                    access_key: access.trim().into(),
                    secret_key: secret.trim().into(),
                })
            }
        }
    })
}

fn take_line(text: &str) -> (&str, &str) {
    match text.find(['\r', '\n']) {
        Some(index) => {
            let mut next = index + 1;
            if text.as_bytes()[index] == b'\r' && text.as_bytes().get(next) == Some(&b'\n') {
                next += 1;
            }
            (&text[..index], &text[next..])
        }
        None => (text, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(arguments: &[&str]) -> Result<ChatOptions, UsageError> {
        let owned: Vec<String> = std::iter::once("chat".to_owned())
            .chain(arguments.iter().map(|argument| (*argument).to_owned()))
            .collect();
        match parse(&owned)? {
            Command::Runtime(runtime) => match *runtime {
                RuntimeCommand::Chat(options) => Ok(options),
                _ => panic!("expected a chat command"),
            },
            _ => panic!("expected a runtime command"),
        }
    }

    #[test]
    fn inline_schema_reaches_chat_options() {
        let options = chat(&["--json-schema", "{\"type\":\"object\"}", "hello"]).unwrap();
        assert_eq!(options.output_schema, "{\"type\":\"object\"}");
        assert!(options.output_schema_file.is_empty());
        assert_eq!(options.prompt, "hello");
    }

    #[test]
    fn schema_file_reaches_chat_options() {
        let options = chat(&["--json-schema-file", "schema.json", "hello"]).unwrap();
        assert_eq!(options.output_schema_file, "schema.json");
        assert!(options.output_schema.is_empty());
    }

    #[test]
    fn schema_flags_are_mutually_exclusive() {
        for arguments in [
            vec!["--json-schema", "{}", "--json-schema-file", "s.json"],
            vec!["--json-schema-file", "s.json", "--json-schema", "{}"],
        ] {
            assert!(chat(&arguments).is_err());
        }
    }

    #[test]
    fn schema_flags_require_a_value() {
        assert!(chat(&["--json-schema"]).is_err());
        assert!(chat(&["--json-schema-file"]).is_err());
    }
}
