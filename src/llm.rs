use crate::{
    extract::{pick_diverse, topic, topic_label, TriviaFact, SKIP_SECTIONS},
    AppState,
};
use std::{collections::HashSet, sync::Arc, time::Duration};

// --- Optional LLM trivia extraction (Gemini API) ---

pub struct LlmJob {
    pub key: String,
    pub title: String,
    pub extract: String,
}

pub const GEMINI_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

pub struct LlmCfg {
    pub url: String,
    pub key: String,
    pub model: String,
}

enum LlmError {
    /// No answer from the model (quota, overload, bad key, network): the job must wait, not be used up.
    Unavailable(String),
    /// The model answered, but not usably.
    BadReply(String),
}

// The free tier allows 10-15 requests a minute and resets its daily quota once a day,
// so the pace stays below that and a refused job is tried again every 15 minutes.
const PACE: Duration = Duration::from_secs(10);
const UNAVAILABLE_PAUSE: Duration = Duration::from_secs(15 * 60);

const LLM_PROMPT: &str = "You extract dinosaur trivia from an article. Pick 5 to 8 surprising, self-contained facts. \
Rules: each fact is exactly ONE sentence of 60-200 characters; copy a sentence from the article almost word for word \
(only swap pronouns for the dinosaur's name) and never add conclusions, explanations or comparisons the article \
does not state; always name the dinosaur explicitly (never 'it' or 'they'); \
cover a MIX of topics: what it ate, where and when it lived (period, environment, neighbours), behaviour, \
discovery stories and the meaning of the name; at most 3 facts about size or anatomy; skip \
classification, specimen codes, citations and scientific disputes. Reply with JSON only: {\"facts\": [\"...\"]}";

// One job at a time; the database holds the backlog.
pub async fn llm_worker(state: AppState, cfg: LlmCfg) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .expect("Failed to initialize LLM HTTP client");

    loop {
        let job = match state.db.next_llm_job() {
            Ok(Some(job)) => job,
            other => {
                if let Err(e) = other {
                    eprintln!("🧠 could not read the LLM backlog ({e})");
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
                continue;
            }
        };

        let mut result = llm_facts(&http, &cfg, &job).await;
        for _ in 0..2 {
            if !matches!(result, Err(LlmError::BadReply(_))) {
                break;
            }
            tokio::time::sleep(PACE).await;
            result = llm_facts(&http, &cfg, &job).await;
        }

        let upgraded = match result {
            Ok(facts) if facts.len() >= 2 => {
                println!("🧠 {}: {} LLM facts replace the heuristic ones", job.title, facts.len());
                state.dino_cache.insert(job.key.clone(), Arc::new(facts.clone())).await;
                let pool_len = state.reservoir.replace_dino(&job.title, &facts);
                state.stats.set_facts(pool_len as u64);
                Some(facts)
            }
            Ok(_) => {
                eprintln!("🧠 {}: too few grounded LLM facts, keeping heuristic ones", job.title);
                None
            }
            Err(LlmError::Unavailable(e)) => {
                eprintln!("🧠 {}: Gemini unavailable ({e}), trying again in 15 minutes", job.title);
                tokio::time::sleep(UNAVAILABLE_PAUSE).await;
                continue;
            }
            Err(LlmError::BadReply(e)) => {
                eprintln!("🧠 {}: LLM failed ({e}), keeping heuristic facts", job.title);
                None
            }
        };
        if let Err(e) = state.db.finish_llm(&job.key, upgraded.as_deref()) {
            eprintln!("🧠 {}: could not save the LLM result ({e})", job.title);
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        tokio::time::sleep(PACE).await;
    }
}

async fn llm_facts(http: &reqwest::Client, cfg: &LlmCfg, job: &LlmJob) -> Result<Vec<TriviaFact>, LlmError> {
    let body = serde_json::json!({
        "systemInstruction": {"parts": [{"text": LLM_PROMPT}]},
        "contents": [{"role": "user", "parts": [{
            "text": format!("Dinosaur: {}\n\nArticle:\n{}", job.title, article_for_llm(&job.extract)),
        }]}],
        "generationConfig": {
            "temperature": 0.2,
            "maxOutputTokens": 2048,
            "responseMimeType": "application/json",
            "responseSchema": {
                "type": "OBJECT",
                "properties": {"facts": {"type": "ARRAY", "items": {"type": "STRING"}}},
                "required": ["facts"]
            },
        },
    });
    let resp = http
        .post(format!("{}/models/{}:generateContent", cfg.url, cfg.model))
        .header("x-goog-api-key", &cfg.key)
        .json(&body)
        .send()
        .await
        .map_err(|e| LlmError::Unavailable(e.to_string()))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| LlmError::Unavailable(e.to_string()))?;
    if !status.is_success() {
        // Google's message names the exhausted quota or the problem with the key.
        let error: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let message = error["error"]["message"].as_str().unwrap_or("no details");
        return Err(LlmError::Unavailable(format!("{status}: {}", message.chars().take(300).collect::<String>())));
    }
    let facts = parse_reply(&text).map_err(LlmError::BadReply)?;
    Ok(keep_grounded(&facts, job))
}

fn parse_reply(text: &str) -> Result<Vec<String>, String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        facts: Vec<String>,
    }
    let resp: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let parts = resp["candidates"][0]["content"]["parts"].as_array().ok_or("no reply text")?;
    let json: String = parts.iter().filter_map(|p| p["text"].as_str()).collect();
    serde_json::from_str::<Reply>(&json).map(|r| r.facts).map_err(|e| e.to_string())
}

fn keep_grounded(raw: &[String], job: &LlmJob) -> Vec<TriviaFact> {
    let name = job.title.split_whitespace().next().unwrap_or("").to_lowercase();
    let wiki_url = format!("https://en.wikipedia.org/wiki/{}", job.title.replace(' ', "_"));
    let mut out: Vec<TriviaFact> = Vec::new();
    for f in raw.iter().map(|f| f.trim()) {
        let ok = (50..=220).contains(&f.len())
            && f.starts_with(|c: char| c.is_uppercase())
            && f.ends_with('.')
            && f.to_lowercase().contains(&name)
            && grounded(f, &job.extract)
            && !out.iter().any(|o| o.fact == f);
        if ok {
            out.push(TriviaFact {
                dino: job.title.clone(),
                category: topic_label(topic(f)).into(),
                fact: f.to_string(),
                wiki_url: wiki_url.clone(),
            });
        }
    }
    // Equal scores keep the model's order; the body cap still applies.
    pick_diverse(out.into_iter().map(|f| (0, f)).collect())
}

// Per top-level section, so a long Description can't crowd out Paleoecology near the end.
const MAX_SECTION_CHARS: usize = 2500;

// Article text minus dry sections, trimmed to keep requests small.
pub fn article_for_llm(extract: &str) -> String {
    let (mut skip, mut sec_len) = (false, 0);
    let mut out = String::new();
    for line in extract.lines().map(str::trim) {
        if line.starts_with("==") && line.ends_with("==") && !line.starts_with("===") {
            let l = line.to_lowercase();
            skip = SKIP_SECTIONS.iter().any(|s| l.contains(s));
            sec_len = 0;
        }
        if skip || line.is_empty() || sec_len >= MAX_SECTION_CHARS {
            continue;
        }
        let part: String = line.chars().take(MAX_SECTION_CHARS - sec_len).collect();
        sec_len += part.chars().count();
        out.push_str(&part);
        out.push('\n');
    }
    out.chars().take(9000).collect()
}

// A fact must be a near-copy: at least this share of its 3-word runs appears verbatim in the article.
const MIN_TRIGRAM_OVERLAP: f64 = 0.7;

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

fn trigram_overlap(fact: &str, article: &str) -> f64 {
    let (f, a) = (words(fact), words(article));
    let seen: HashSet<&[String]> = a.windows(3).collect();
    let total = f.windows(3).count();
    if total == 0 {
        return 0.0;
    }
    f.windows(3).filter(|w| seen.contains(w)).count() as f64 / total as f64
}

// Guards against model invention: every number and ~all long words must appear in the article,
// and the sentence itself must be a near-copy (stitched-together real words still fail).
fn grounded(fact: &str, article: &str) -> bool {
    let art = article.to_lowercase();
    let toks: Vec<String> = fact
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 4 || w.chars().any(|c| c.is_ascii_digit()))
        .map(String::from)
        .collect();
    if toks.is_empty() {
        return false;
    }
    let hits = toks.iter().filter(|w| art.contains(w.as_str())).count();
    let numbers_ok = toks
        .iter()
        .filter(|w| w.chars().any(|c| c.is_ascii_digit()))
        .all(|w| art.contains(w.as_str()));
    numbers_ok && hits * 100 >= toks.len() * 85 && trigram_overlap(fact, article) >= MIN_TRIGRAM_OVERLAP
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grounding_accepts_near_copies_and_rejects_inventions() {
        let art = "Tyrannosaurus had a bite force of up to 57,000 newtons and teeth 30 cm long.";
        assert!(grounded("Tyrannosaurus had a bite force of up to 57,000 newtons.", art));
        assert!(!grounded("Tyrannosaurus could run at 70 kilometres per hour across open plains.", art));
        // real words and numbers, rearranged into a claim the article never makes
        assert!(!grounded("Teeth 30 cm long and a bite force of up to 57,000 newtons had Tyrannosaurus.", art));
    }

    const ARTICLE: &str = "Nigersaurus had a wide muzzle filled with more than 500 teeth. Nigersaurus lived in what is now Niger.";

    /// Answers every Gemini call with `status` and `reply`, and hands back the request it got.
    async fn fake_gemini(
        status: u16,
        reply: serde_json::Value,
    ) -> (LlmCfg, tokio::sync::mpsc::UnboundedReceiver<(String, String, serde_json::Value)>) {
        use axum::{extract::Json, http::{HeaderMap, StatusCode, Uri}, routing::post, Router};
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route(
            "/{*path}",
            post(move |uri: Uri, headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                let key = headers["x-goog-api-key"].to_str().unwrap().to_string();
                tx.send((uri.to_string(), key, body)).unwrap();
                (StatusCode::from_u16(status).unwrap(), Json(reply))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (LlmCfg { url, key: "test-key".into(), model: "test-model".into() }, rx)
    }

    fn job() -> LlmJob {
        LlmJob { key: "Nigersaurus".into(), title: "Nigersaurus".into(), extract: ARTICLE.into() }
    }

    #[tokio::test]
    async fn asks_gemini_for_json_and_keeps_only_grounded_facts() {
        let text = serde_json::json!({"facts": [
            "Nigersaurus had a wide muzzle filled with more than 500 teeth.",
            "Nigersaurus could run faster than any other dinosaur ever found.",
        ]});
        let reply = serde_json::json!({"candidates": [{"content": {"parts": [{"text": text.to_string()}]}}]});
        let (cfg, mut rx) = fake_gemini(200, reply).await;
        let Ok(facts) = llm_facts(&reqwest::Client::new(), &cfg, &job()).await else { panic!("expected facts") };
        assert_eq!(facts.len(), 1);
        assert!(facts[0].fact.contains("500 teeth"));

        let (path, key, body) = rx.recv().await.unwrap();
        assert_eq!((path.as_str(), key.as_str()), ("/models/test-model:generateContent", "test-key"));
        assert_eq!(body["generationConfig"]["responseMimeType"], "application/json");
        assert!(body["contents"][0]["parts"][0]["text"].as_str().unwrap().contains(ARTICLE));
    }

    #[tokio::test]
    async fn api_refusals_keep_the_job_but_a_bad_reply_does_not() {
        for status in [400, 403, 429, 503] {
            let (cfg, _rx) = fake_gemini(status, serde_json::json!({})).await;
            let r = llm_facts(&reqwest::Client::new(), &cfg, &job()).await;
            assert!(matches!(r, Err(LlmError::Unavailable(_))), "{status} must keep the job");
        }
        let (cfg, _rx) = fake_gemini(200, serde_json::json!({"candidates": []})).await;
        let r = llm_facts(&reqwest::Client::new(), &cfg, &job()).await;
        assert!(matches!(r, Err(LlmError::BadReply(_))));
    }

    #[test]
    fn article_for_llm_drops_dry_sections_and_caps_length() {
        let text = format!(
            "Intro text.\n== Description ==\nGood body.\n{}\n== References ==\nCite me.\n== Paleoecology ==\nLived by a lake.\n{}",
            "x".repeat(20_000),
            "y".repeat(5 * MAX_SECTION_CHARS)
        );
        let out = article_for_llm(&text);
        assert!(out.contains("Good body.") && !out.contains("Cite me."));
        assert!(out.contains("Lived by a lake."), "a long Description must not push later sections out");
        assert!(out.chars().count() <= 9000);
    }
}
