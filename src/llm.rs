use crate::{
    extract::{pick_diverse, topic, topic_label, TriviaFact, SKIP_SECTIONS},
    AppState,
};
use std::{collections::HashSet, sync::Arc, time::Duration};

// --- Optional LLM trivia extraction (Ollama sidecar) ---

pub struct LlmJob {
    pub key: String,
    pub title: String,
    pub extract: String,
}

pub struct LlmCfg {
    pub url: String,
    pub model: String,
    pub threads: u32,
}

const LLM_PROMPT: &str = "You extract dinosaur trivia from an article. Pick 5 to 8 surprising, self-contained facts. \
Rules: each fact is exactly ONE sentence of 60-200 characters; copy a sentence from the article almost word for word \
(only swap pronouns for the dinosaur's name) and never add conclusions, explanations or comparisons the article \
does not state; always name the dinosaur explicitly (never 'it' or 'they'); \
cover a MIX of topics: what it ate, where and when it lived (period, environment, neighbours), behaviour, \
discovery stories and the meaning of the name; at most 3 facts about size or anatomy; skip \
classification, specimen codes, citations and scientific disputes. Reply with JSON only: {\"facts\": [\"...\"]}";

// One job at a time keeps the CPU-only sidecar from thrashing; the database holds the backlog.
pub async fn llm_worker(state: AppState, cfg: LlmCfg) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(900))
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

        // The sidecar may be stopped, or still pulling the model at startup.
        while !model_ready(&http, &cfg).await {
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
        let mut result = Err(String::new());
        for attempt in 0..3 {
            result = llm_facts(&http, &cfg, &job).await;
            if result.is_ok() {
                break;
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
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
            // A stopped sidecar must not use up the backlog: keep the job for when it is back.
            Err(_) if !model_ready(&http, &cfg).await => continue,
            Err(e) => {
                eprintln!("🧠 {}: LLM failed ({e}), keeping heuristic facts", job.title);
                None
            }
        };
        if let Err(e) = state.db.finish_llm(&job.key, upgraded.as_deref()) {
            eprintln!("🧠 {}: could not save the LLM result ({e})", job.title);
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }
}

async fn model_ready(http: &reqwest::Client, cfg: &LlmCfg) -> bool {
    match http.get(format!("{}/api/tags", cfg.url)).send().await {
        Ok(r) => r.text().await.is_ok_and(|t| t.contains(&cfg.model)),
        Err(_) => false,
    }
}

async fn llm_facts(http: &reqwest::Client, cfg: &LlmCfg, job: &LlmJob) -> Result<Vec<TriviaFact>, String> {
    let body = serde_json::json!({
        "model": cfg.model,
        "stream": false,
        "format": {
            "type": "object",
            "properties": {"facts": {"type": "array", "items": {"type": "string"}}},
            "required": ["facts"]
        },
        // num_thread must match the sidecar's CPU quota (extra threads get throttled to a crawl);
        // num_predict stops a runaway generation from holding the single worker.
        "options": {"temperature": 0.2, "num_ctx": 4096, "num_thread": cfg.threads, "num_predict": 500},
        "messages": [
            {"role": "system", "content": LLM_PROMPT},
            {"role": "user", "content": format!("Dinosaur: {}\n\nArticle:\n{}", job.title, article_for_llm(&job.extract))},
        ],
    });
    let resp: serde_json::Value = http
        .post(format!("{}/api/chat", cfg.url))
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    let content = resp["message"]["content"].as_str().ok_or("no message content")?;
    let parsed: serde_json::Value = serde_json::from_str(content).map_err(|e| e.to_string())?;
    let raw = parsed["facts"].as_array().ok_or("no facts array")?;

    let name = job.title.split_whitespace().next().unwrap_or("").to_lowercase();
    let wiki_url = format!("https://en.wikipedia.org/wiki/{}", job.title.replace(' ', "_"));
    let mut out: Vec<TriviaFact> = Vec::new();
    for f in raw.iter().filter_map(|v| v.as_str()).map(str::trim) {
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
    Ok(pick_diverse(out.into_iter().map(|f| (0, f)).collect()))
}

// Per top-level section, so a long Description can't crowd out Paleoecology near the end.
const MAX_SECTION_CHARS: usize = 2500;

// Article text minus dry sections, trimmed to fit the model's 4k context.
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

// Guards against small-model invention: every number and ~all long words must appear in the article,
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
