use std::{env, path::PathBuf};

/// Everything is configured through env vars; defaults are fully local.
#[derive(Clone)]
pub struct Config {
    /// Where meetings live: one directory per meeting.
    pub root: PathBuf,
    /// Parakeet TDT 0.6B v3 ONNX directory.
    pub parakeet: PathBuf,
    /// whisper.cpp ggml model file.
    pub model: PathBuf,
    /// whisper large-v2 ggml model, next to `model`; slower than turbo, often more accurate.
    pub model_v2: PathBuf,
    /// Silero VAD model (ggml), next to the whisper model; drops non-speech before transcription.
    pub vad: PathBuf,
    /// Whisper language code, comma-separated candidates (picked per utterance), or "auto".
    pub lang: String,
    /// Names and jargon from `$MERKWERK_DIR/vocab.txt` (one term per line), as "a, b, c".
    /// Used by the notes step to fix misrecognitions; whisper itself gets no prompt, because a
    /// glossary there biases it ("Okay" became "OKR") and the transcript should stay raw.
    pub vocab: Option<String>,
    pub llm_key: Option<String>,
    /// How the notes name the person recording (`me` in transcripts).
    pub me: String,
    /// App, bundle id or window-title fragments never captured; defaults plus `MERKWERK_SCREEN_IGNORE`.
    pub screen_ignore: Vec<String>,
}

pub const PARAKEET_URL: &str = "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main";
/// int8 exports: about a quarter of the fp32 size at near-identical accuracy.
pub const PARAKEET_FILES: [&str; 3] = ["encoder-model.int8.onnx", "decoder_joint-model.int8.onnx", "vocab.txt"];
pub const VAD_URL: &str = "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin";
pub const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin";
pub const MODEL_V2_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v2-q5_0.bin";
/// Process name fragments never recorded unless `MERKWERK_IGNORE` replaces them: other recorders, dictation tools.
pub const DEFAULT_IGNORE: &str = "merkwerk,screenpipe,openwhispr,handy";
/// Notes servers offered in the menu: (label, chat completions URL). The first is the default.
pub const LLM_SERVERS: [(&str, &str); 2] = [
    ("Ollama", "http://localhost:11434/v1/chat/completions"),
    ("LM Studio", "http://localhost:1234/v1/chat/completions"),
];

impl Config {
    pub fn from_env() -> Self {
        let var = |k: &str| env::var(k).ok().filter(|v| !v.is_empty());
        let root = var("MERKWERK_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("merkwerk"));
        let model = var("MERKWERK_MODEL")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("models/ggml-large-v3-turbo-q5_0.bin"));
        Config {
            vocab: std::fs::read_to_string(root.join("vocab.txt"))
                .ok()
                .map(|v| {
                    v.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|v| !v.is_empty()),
            vad: model.with_file_name("ggml-silero-v5.1.2.bin"),
            parakeet: model.with_file_name("parakeet-tdt-0.6b-v3"),
            model_v2: model.with_file_name("ggml-large-v2-q5_0.bin"),
            model,
            lang: var("MERKWERK_LANG").unwrap_or_else(|| "en,de".into()),
            llm_key: var("MERKWERK_LLM_KEY"),
            me: var("MERKWERK_ME")
                .unwrap_or_else(|| crate::platform::system::account_first_name().unwrap_or_else(|| "me".into())),
            screen_ignore: list(&format!(
                "{},{}",
                crate::platform::screen::DEFAULT_IGNORE,
                var("MERKWERK_SCREEN_IGNORE").unwrap_or_default()
            )),
            root,
        }
    }
}

/// Comma-separated, trimmed, lowercased, empties dropped.
fn list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// `HOME`, or `USERPROFILE` on Windows.
pub fn home() -> PathBuf {
    PathBuf::from(
        env::var_os("HOME")
            .or_else(|| env::var_os("USERPROFILE"))
            .expect("HOME not set"),
    )
}

impl Config {
    /// Speech-to-text engine, `parakeet`, `whisper` or `whisper-v2`: env var, else the menu choice, else parakeet.
    pub fn engine(&self) -> String {
        chosen(&self.root, "MERKWERK_ENGINE", "engine", "parakeet")
    }

    /// LLM for notes and work logs: env var, else the menu choice, else gemma4.
    pub fn llm_model(&self) -> String {
        chosen(&self.root, "MERKWERK_LLM_MODEL", "llm_model", "gemma4")
    }

    /// Chat completions endpoint for notes: env var, else the menu choice, else Ollama.
    /// Any OpenAI-compatible endpoint works (Ollama, LM Studio, OpenAI, OpenRouter...).
    pub fn llm_url(&self) -> String {
        chosen(&self.root, "MERKWERK_LLM_URL", "llm_url", LLM_SERVERS[0].1)
    }

    /// Screen activity on start: `MERKWERK_SCREEN` (0 or 1), else the menu choice, else on.
    pub fn screen_enabled(&self) -> bool {
        match std::env::var("MERKWERK_SCREEN").ok().as_deref() {
            Some("0") => false,
            Some(_) => true,
            None => setting(&self.root, "screen").and_then(|v| v.as_bool()).unwrap_or(true),
        }
    }

    /// "merkwerk is transcribing" over the camera through OBS while recording: `MERKWERK_WATERMARK`
    /// (0 or 1), else the menu choice, else off.
    pub fn watermark(&self) -> bool {
        match std::env::var("MERKWERK_WATERMARK").ok().as_deref() {
            Some("0") => false,
            Some(_) => true,
            None => setting(&self.root, "watermark")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        }
    }

    /// The watermark's text: settings.json `watermark_text`, else the default.
    pub fn watermark_text(&self) -> String {
        chosen(
            &self.root,
            "MERKWERK_WATERMARK_TEXT",
            "watermark_text",
            "merkwerk is transcribing this call",
        )
    }

    /// obs-websocket address for the camera watermark: `MERKWERK_OBS` (host:port), else OBS's default.
    pub fn obs_addr(&self) -> String {
        chosen(&self.root, "MERKWERK_OBS", "obs", "127.0.0.1:4455")
    }

    /// obs-websocket password: `MERKWERK_OBS_PASSWORD`, else settings.json `obs_password`, else none.
    pub fn obs_password(&self) -> String {
        chosen(&self.root, "MERKWERK_OBS_PASSWORD", "obs_password", "")
    }

    /// OpenAI-compatible model list (`GET /v1/models`) of the notes server.
    pub fn models_url(&self) -> Option<String> {
        let url = self.llm_url();
        let (base, _) = url.split_once("/v1/")?;
        Some(format!("{base}/v1/models"))
    }

    /// Process name fragments whose mic use is not a call (other recorders, dictation tools):
    /// `MERKWERK_IGNORE` (else the defaults) plus settings.json `ignore`, minus settings.json
    /// `allow` (both set by "Never record" and "Record again" in the app).
    pub fn ignore(&self) -> Vec<String> {
        let base = std::env::var("MERKWERK_IGNORE").ok().filter(|v| !v.is_empty());
        let mut all = list(base.as_deref().unwrap_or(DEFAULT_IGNORE));
        all.extend(apps(&self.root, "ignore"));
        let allow = apps(&self.root, "allow");
        // An allowed name lifts every fragment it matches ("Zoom.us" lifts "zoom").
        all.retain(|f| !allow.iter().any(|a| a.contains(f.as_str())));
        all
    }
}

/// A settings.json list of app names, lowercased.
fn apps(root: &std::path::Path, key: &str) -> Vec<String> {
    match setting(root, key) {
        Some(serde_json::Value::Array(v)) => v.iter().filter_map(|v| v.as_str()).flat_map(list).collect(),
        _ => vec![],
    }
}

fn chosen(root: &std::path::Path, env: &str, key: &str, default: &str) -> String {
    std::env::var(env)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| setting(root, key).and_then(|v| v.as_str().map(String::from)))
        .unwrap_or_else(|| default.into())
}

/// `settings.json`: choices made in the app (recording mode, models).
pub fn setting(root: &std::path::Path, key: &str) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(root.join("settings.json")).ok()?;
    serde_json::from_str::<serde_json::Value>(&raw).ok()?.get(key).cloned()
}

pub fn set_setting(root: &std::path::Path, key: &str, value: serde_json::Value) -> std::io::Result<()> {
    let path = root.join("settings.json");
    let mut all: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    all.insert(key.into(), value);
    std::fs::create_dir_all(root)?;
    std::fs::write(path, serde_json::to_string_pretty(&all)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_choice_overrides_default_and_merges_settings() {
        let root = std::env::temp_dir().join(format!("merkwerk-test-{}", std::process::id()));
        set_setting(&root, "screen", false.into()).unwrap();
        set_setting(&root, "llm_model", "gemma4:26b".into()).unwrap();
        assert_eq!(
            chosen(&root, "MERKWERK_TEST_UNSET", "llm_model", "gemma4"),
            "gemma4:26b"
        );
        assert_eq!(chosen(&root, "MERKWERK_TEST_UNSET", "engine", "parakeet"), "parakeet");
        assert_eq!(
            setting(&root, "screen"),
            Some(false.into()),
            "earlier keys survive later writes"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ignore_follows_settings() {
        let root = std::env::temp_dir().join(format!("merkwerk-test-ignore-{}", std::process::id()));
        set_setting(&root, "ignore", serde_json::json!(["Handy2"])).unwrap();
        let cfg = Config {
            root: root.clone(),
            ..Config::from_env()
        };
        assert!(cfg.ignore().contains(&"handy2".to_string()));
        set_setting(&root, "allow", serde_json::json!(["Handy"])).unwrap();
        assert!(
            !cfg.ignore().contains(&"handy".to_string()),
            "allow overrides the defaults"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
