use std::{
    env,
    error::Error,
    fmt,
    path::{Path, PathBuf},
};

use futures_util::{SinkExt, StreamExt};
use openai_api_rust::{
    Auth, Message as ChatMessage, OpenAI, Role,
    chat::{ChatApi, ChatBody},
};
use rustui_client::crypto::Crypto;
use tokio_tungstenite::{connect_async, tungstenite::Message};

const DEFAULT_SERVER: &str = "ws://127.0.0.1:8080";
const DEFAULT_API_URL: &str = "https://api.openai.com/v1/";
const DEFAULT_MODEL: &str = "gpt-4o-mini";
const DEFAULT_MAX_TOKENS: i32 = 700;
const DEFAULT_TEMPERATURE: f32 = 0.7;
const MAX_HISTORY_MESSAGES: usize = 24;

#[derive(Debug, Clone)]
struct Config {
    server: String,
    username: String,
    password: String,
    room: String,
    key: String,
    env_path: Option<PathBuf>,
    api_url: String,
    model: String,
    max_tokens: i32,
    temperature: f32,
    api_url_from_cli: bool,
    model_from_cli: bool,
}

impl Config {
    fn from_args() -> Result<Self, String> {
        let mut config = Self {
            server: DEFAULT_SERVER.to_string(),
            username: String::new(),
            password: String::new(),
            room: String::new(),
            key: String::new(),
            env_path: None,
            api_url: DEFAULT_API_URL.to_string(),
            model: DEFAULT_MODEL.to_string(),
            max_tokens: DEFAULT_MAX_TOKENS,
            temperature: DEFAULT_TEMPERATURE,
            api_url_from_cli: false,
            model_from_cli: false,
        };

        let mut args = env::args().skip(1).peekable();
        while let Some(arg) = args.next() {
            if arg == "--help" || arg == "-h" {
                return Err(usage());
            }

            let (name, value) = match arg.split_once('=') {
                Some((name, value)) => (name.to_string(), value.to_string()),
                None if arg.starts_with("--") => {
                    let value = args
                        .next()
                        .ok_or_else(|| format!("Missing value for {arg}\n\n{}", usage()))?;
                    (arg, value)
                }
                None => return Err(format!("Unknown argument: {arg}\n\n{}", usage())),
            };

            match name.as_str() {
                "--server" => {
                    if !value.trim().is_empty() {
                        config.server = value;
                    }
                }
                "--username" => config.username = value,
                "--password" => config.password = value,
                "--room" => config.room = value,
                "--key" => config.key = value,
                "--env" => {
                    if value.trim().is_empty() {
                        return Err(format!("--env requires a file path\n\n{}", usage()));
                    }
                    config.env_path = Some(PathBuf::from(value));
                }
                "--api-url" | "--openai-api-url" => {
                    config.api_url = normalize_api_url(&value)?;
                    config.api_url_from_cli = true;
                }
                "--model" => {
                    if !value.trim().is_empty() {
                        config.model = value;
                        config.model_from_cli = true;
                    }
                }
                "--max-tokens" => {
                    config.max_tokens = value
                        .parse::<i32>()
                        .map_err(|_| "--max-tokens must be an integer".to_string())?;
                    if config.max_tokens <= 0 {
                        return Err("--max-tokens must be greater than zero".to_string());
                    }
                }
                "--temperature" => {
                    config.temperature = value
                        .parse::<f32>()
                        .map_err(|_| "--temperature must be a number".to_string())?;
                    if !(0.0..=2.0).contains(&config.temperature) {
                        return Err("--temperature must be between 0 and 2".to_string());
                    }
                }
                _ => return Err(format!("Unknown argument: {name}\n\n{}", usage())),
            }
        }

        let missing: Vec<&str> = [
            ("--username", config.username.trim().is_empty()),
            ("--password", config.password.trim().is_empty()),
            ("--room", config.room.trim().is_empty()),
            ("--key", config.key.trim().is_empty()),
        ]
        .into_iter()
        .filter_map(|(name, is_missing)| is_missing.then_some(name))
        .collect();

        if !missing.is_empty() {
            return Err(format!(
                "Missing required argument(s): {}\n\n{}",
                missing.join(", "),
                usage()
            ));
        }

        Ok(config)
    }

    fn room_url(&self) -> String {
        format!("{}/room/{}", self.server.trim_end_matches('/'), self.room)
    }

    fn apply_env_overrides(&mut self) -> Result<(), String> {
        if !self.api_url_from_cli {
            if let Ok(api_url) = env::var("OPENAI_API_URL") {
                if !api_url.trim().is_empty() {
                    self.api_url = normalize_api_url(&api_url)?;
                }
            }
        }

        if !self.model_from_cli {
            if let Ok(model) = env::var("OPENAI_MODEL") {
                if !model.trim().is_empty() {
                    self.model = model;
                }
            }
        }

        Ok(())
    }

    fn system_prompt(&self) -> String {
        format!(
            "You are {username}, an AI participant in the '{room}' RustUI chat room. \
             Reply naturally, helpfully, and concisely. Messages from people are prefixed \
             with their username. Do not prefix your own response with your username.",
            username = self.username,
            room = self.room
        )
    }
}

#[derive(Debug, Clone)]
struct Turn {
    role: TurnRole,
    content: String,
}

#[derive(Debug, Clone, Copy)]
enum TurnRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BotErrorKind {
    Retry,
    Fatal,
}

#[derive(Debug)]
struct BotError {
    kind: BotErrorKind,
    message: String,
}

impl fmt::Display for BotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl Error for BotError {}

type BotResult<T> = Result<T, BotError>;

fn retry(message: impl Into<String>) -> BotError {
    BotError {
        kind: BotErrorKind::Retry,
        message: message.into(),
    }
}

fn fatal(message: impl Into<String>) -> BotError {
    BotError {
        kind: BotErrorKind::Fatal,
        message: message.into(),
    }
}

fn usage() -> String {
    [
        "Usage:",
        "  cargo run -p rustui-ai -- --username=<user> --password=<pass> --room=<room> --key=<key> --server=<ws-url> --api-url=<api-url> --model=<model>",
        "",
        "Options:",
        "  --server=<url>       WebSocket server URL (default: ws://127.0.0.1:8080)",
        "  --username=<name>    Bot username created with rustui-management",
        "  --password=<pass>    Bot password",
        "  --room=<room>        Room to join",
        "  --key=<secret>       Shared chat encryption key",
        "  --env=<path>         Load OPENAI_API_KEY, OPENAI_API_URL, and OPENAI_MODEL from this env file instead of ./.env",
        "  --api-url=<url>      OpenAI-compatible API base URL (default: https://api.openai.com/v1/)",
        "  --model=<model>      Chat model (default: gpt-4o-mini)",
        "  --max-tokens=<n>     Maximum response tokens (default: 700)",
        "  --temperature=<n>    Sampling temperature from 0 to 2 (default: 0.7)",
    ]
    .join("\n")
}

fn normalize_api_url(api_url: &str) -> Result<String, String> {
    let api_url = api_url.trim();
    if api_url.is_empty() {
        return Err("--api-url requires a URL".to_string());
    }

    if !(api_url.starts_with("http://") || api_url.starts_with("https://")) {
        return Err("--api-url must start with http:// or https://".to_string());
    }

    Ok(format!("{}/", api_url.trim_end_matches('/')))
}

fn load_env(env_path: Option<&Path>) -> BotResult<()> {
    if let Some(path) = env_path {
        dotenvy::from_path(path).map_err(|err| {
            fatal(format!(
                "Failed to load env file '{}': {err}",
                path.display()
            ))
        })?;
        return Ok(());
    }

    let default_path = env::current_dir()
        .map_err(|err| fatal(format!("Failed to read current directory: {err}")))?
        .join(".env");

    if default_path.exists() {
        dotenvy::from_path(&default_path).map_err(|err| {
            fatal(format!(
                "Failed to load env file '{}': {err}",
                default_path.display()
            ))
        })?;
    }

    Ok(())
}

fn ensure_openai_api_key() -> BotResult<()> {
    env::var("OPENAI_API_KEY")
        .map(|_| ())
        .map_err(|_| fatal("OPENAI_API_KEY is required in the environment or env file"))
}

fn trim_history(history: &mut Vec<Turn>) {
    if history.len() > MAX_HISTORY_MESSAGES {
        let remove_count = history.len() - MAX_HISTORY_MESSAGES;
        history.drain(0..remove_count);
    }
}

fn request_ai_response(
    api_url: &str,
    model: &str,
    max_tokens: i32,
    temperature: f32,
    system_prompt: &str,
    history: Vec<Turn>,
) -> Result<String, String> {
    let auth = Auth::from_env().map_err(|err| format!("OpenAI auth error: {err:?}"))?;
    let openai = OpenAI::new(auth, api_url);

    let mut messages = Vec::with_capacity(history.len() + 1);
    messages.push(ChatMessage {
        role: Role::System,
        content: system_prompt.to_string(),
    });

    for turn in history {
        messages.push(ChatMessage {
            role: match turn.role {
                TurnRole::User => Role::User,
                TurnRole::Assistant => Role::Assistant,
            },
            content: turn.content,
        });
    }

    let body = ChatBody {
        model: model.to_string(),
        max_tokens: Some(max_tokens),
        temperature: Some(temperature),
        top_p: None,
        n: Some(1),
        stream: Some(false),
        stop: None,
        presence_penalty: None,
        frequency_penalty: None,
        logit_bias: None,
        user: None,
        messages,
    };

    let response = openai
        .chat_completion_create(&body)
        .map_err(|err| format!("OpenAI chat completion error: {err:?}"))?;

    let content = response
        .choices
        .into_iter()
        .next()
        .and_then(|choice| choice.message)
        .map(|message| message.content.trim().to_string())
        .ok_or_else(|| "OpenAI returned no assistant message".to_string())?;

    if content.is_empty() {
        return Err("OpenAI returned an empty assistant message".to_string());
    }

    Ok(content)
}

#[tokio::main]
async fn main() {
    if env::args()
        .skip(1)
        .any(|arg| arg == "--help" || arg == "-h")
    {
        println!("{}", usage());
        return;
    }

    if let Err(err) = run().await {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

async fn run() -> BotResult<()> {
    let mut config = Config::from_args().map_err(fatal)?;
    load_env(config.env_path.as_deref())?;
    config.apply_env_overrides().map_err(fatal)?;
    ensure_openai_api_key()?;

    let mut retry_delay = 1u64;
    loop {
        match run_session(&config).await {
            Ok(()) => return Ok(()),
            Err(err) if err.kind == BotErrorKind::Fatal => return Err(err),
            Err(err) => {
                eprintln!("{err}. Reconnecting in {retry_delay}s...");
                tokio::time::sleep(std::time::Duration::from_secs(retry_delay)).await;
                retry_delay = (retry_delay * 2).min(30);
            }
        }
    }
}

async fn run_session(config: &Config) -> BotResult<()> {
    let room_url = config.room_url();
    println!("Connecting to {room_url} as {}...", config.username);

    let (ws_stream, _) = connect_async(&room_url)
        .await
        .map_err(|err| retry(format!("Failed to connect to {room_url}: {err}")))?;
    let (mut write, mut read) = ws_stream.split();

    let auth_msg = serde_json::json!({
        "Auth": {
            "username": config.username,
            "password": config.password
        }
    });
    write
        .send(Message::Text(auth_msg.to_string()))
        .await
        .map_err(|err| retry(format!("Failed to send auth message: {err}")))?;

    loop {
        match read.next().await {
            Some(Ok(Message::Text(text))) => {
                let json = serde_json::from_str::<serde_json::Value>(&text)
                    .map_err(|err| retry(format!("Invalid server message during auth: {err}")))?;
                match json.get("type").and_then(|value| value.as_str()) {
                    Some("authenticated") => break,
                    Some("error") => {
                        let msg = json
                            .get("msg")
                            .and_then(|value| value.as_str())
                            .unwrap_or("Authentication failed");
                        return Err(fatal(format!("Server rejected bot login: {msg}")));
                    }
                    _ => {}
                }
            }
            Some(Ok(Message::Ping(payload))) => {
                write
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|err| retry(format!("Failed to send pong: {err}")))?;
            }
            Some(Ok(Message::Close(_))) => return Err(retry("Server closed connection")),
            Some(Ok(_)) => {}
            Some(Err(err)) => return Err(retry(format!("WebSocket error: {err}"))),
            None => return Err(retry("Server disconnected during authentication")),
        }
    }

    println!(
        "Joined room '{}' as {} using model {} at {}.",
        config.room, config.username, config.model, config.api_url
    );

    let crypto = Crypto::new(&config.key);
    let system_prompt = config.system_prompt();
    let mut history: Vec<Turn> = Vec::new();
    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(30));

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                write
                    .send(Message::Ping(vec![]))
                    .await
                    .map_err(|err| retry(format!("Failed to send heartbeat: {err}")))?;
            }
            msg = read.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
                            eprintln!("Skipping invalid server message: {text}");
                            continue;
                        };

                        match json.get("type").and_then(|value| value.as_str()) {
                            Some("message") => {
                                let from = json
                                    .get("from")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("unknown");
                                if from == config.username {
                                    continue;
                                }

                                let encrypted_text = json
                                    .get("msg")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");

                                let plaintext = match crypto.decrypt(encrypted_text) {
                                    Ok(text) => text,
                                    Err(err) => {
                                        eprintln!("Could not decrypt message from {from}: {err}");
                                        continue;
                                    }
                                };

                                let plaintext = plaintext.trim().to_string();
                                if plaintext.is_empty() {
                                    continue;
                                }

                                println!("{from}: {plaintext}");
                                history.push(Turn {
                                    role: TurnRole::User,
                                    content: format!("{from}: {plaintext}"),
                                });
                                trim_history(&mut history);

                                let request_history = history.clone();
                                let request_api_url = config.api_url.clone();
                                let request_model = config.model.clone();
                                let request_system_prompt = system_prompt.clone();
                                let request_max_tokens = config.max_tokens;
                                let request_temperature = config.temperature;

                                let reply = match tokio::task::spawn_blocking(move || {
                                    request_ai_response(
                                        &request_api_url,
                                        &request_model,
                                        request_max_tokens,
                                        request_temperature,
                                        &request_system_prompt,
                                        request_history,
                                    )
                                })
                                .await
                                {
                                    Ok(Ok(reply)) => reply,
                                    Ok(Err(err)) => {
                                        eprintln!("OpenAI request failed: {err}");
                                        continue;
                                    }
                                    Err(err) => {
                                        eprintln!("OpenAI worker failed: {err}");
                                        continue;
                                    }
                                };

                                println!("{}: {}", config.username, reply);
                                history.push(Turn {
                                    role: TurnRole::Assistant,
                                    content: reply.clone(),
                                });
                                trim_history(&mut history);

                                let encrypted_reply = crypto
                                    .encrypt(&reply)
                                    .map_err(|err| retry(format!("Failed to encrypt reply: {err}")))?;
                                let send_msg = serde_json::json!({
                                    "Broadcast": {
                                        "msg": encrypted_reply
                                    }
                                });

                                write
                                    .send(Message::Text(send_msg.to_string()))
                                    .await
                                    .map_err(|err| retry(format!("Failed to broadcast reply: {err}")))?;
                            }
                            Some("system") => {
                                if let Some(msg) = json.get("msg").and_then(|value| value.as_str()) {
                                    println!("system: {msg}");
                                }
                            }
                            Some("list") => {
                                if let Some(clients) = json.get("clients").and_then(|value| value.as_array()) {
                                    let names = clients
                                        .iter()
                                        .filter_map(|value| value.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    println!("participants: {names}");
                                }
                            }
                            Some("error") => {
                                let msg = json
                                    .get("msg")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("Unknown server error");
                                eprintln!("server error: {msg}");
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        write
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|err| retry(format!("Failed to send pong: {err}")))?;
                    }
                    Some(Ok(Message::Close(_))) => return Err(retry("Server closed connection")),
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(retry(format!("WebSocket error: {err}"))),
                    None => return Err(retry("Server disconnected")),
                }
            }
        }
    }
}
