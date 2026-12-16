mod db;
mod extract;
mod genera;
mod limiter;
mod llm;
mod render;
mod reservoir;
mod stats;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Router,
};
use db::Db;
use extract::{extract_trivia_nuggets, TriviaFact};
use llm::{article_for_llm, llm_worker, LlmCfg, GEMINI_URL};
use moka::future::Cache;
use rand::seq::SliceRandom;
use render::{render_fact, Params};
use reservoir::{Reservoir, RESERVOIR_CAP};
use stats::Stats24h;
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use tower_governor::{GovernorLayer, governor::GovernorConfigBuilder};

const DINO_POOL: &[&str] = &[
    "Tyrannosaurus", "Triceratops", "Velociraptor", "Stegosaurus", "Spinosaurus",
    "Ankylosaurus", "Brachiosaurus", "Allosaurus", "Parasaurolophus", "Carnotaurus",
    "Therizinosaurus", "Deinonychus", "Pachycephalosaurus", "Diplodocus", "Iguanodon",
    "Giganotosaurus", "Archaeopteryx", "Baryonyx", "Corythosaurus", "Gallimimus",
    "Maiasaura", "Microraptor", "Oviraptor", "Plateosaurus", "Protoceratops",
    "Styracosaurus", "Utahraptor", "Compsognathus", "Dilophosaurus", "Edmontosaurus",
    "Kentrosaurus", "Megalosaurus", "Amargasaurus", "Concavenator", "Dreadnoughtus",
];

#[derive(Clone)]
pub struct AppState {
    pub reservoir: Arc<Reservoir>,
    pub dino_cache: Cache<String, Arc<Vec<TriviaFact>>>,
    pub http: reqwest::Client,
    pub wiki_sem: Arc<Semaphore>,
    pub stats: Arc<Stats24h>,
    pub db: Arc<Db>,
}

#[tokio::main]
async fn main() {
    let user_agent = std::env::var("WIKI_USER_AGENT").unwrap_or_else(|_| {
        "dino-trivia/1.0 (https://dinofacts.fyi; hello@radomski.dev) reqwest/0.12".to_string()
    });

    let http = reqwest::Client::builder()
        .user_agent(user_agent)
        .timeout(Duration::from_secs(10))
        .build()
        .expect("Failed to initialize HTTP client");

    let db_path = std::env::var("DB_PATH").unwrap_or_else(|_| ":memory:".into());
    let db = Db::open(&db_path).unwrap_or_else(|e| panic!("Failed to open facts database {db_path}: {e}"));

    let state = AppState {
        reservoir: Arc::new(Reservoir::new(
            vec![TriviaFact {
                dino: "Tyrannosaurus".into(),
                category: "Paleobiology".into(),
                fact: "Tyrannosaurus had the highest bite force of any terrestrial animal, capable of crushing solid bone with up to 35,000 to 57,000 newtons of force.".into(),
                wiki_url: "https://en.wikipedia.org/wiki/Tyrannosaurus".into(),
            }],
            RESERVOIR_CAP,
        )),
        dino_cache: Cache::builder()
            .max_capacity(10_000)
            .build(),
        http,
        wiki_sem: Arc::new(Semaphore::new(2)),
        stats: Arc::new(Stats24h::new()),
        db: Arc::new(db),
    };
    let restored = restore(&state).await.expect("Failed to read the facts database");
    println!("🦕 {restored} dinosaurs restored from {db_path}");

    // Optional LLM upgrade path: only active when GEMINI_API_KEY is set (Compose passes an empty one through).
    if let Some(key) = std::env::var("GEMINI_API_KEY").ok().filter(|k| !k.is_empty()) {
        let model = std::env::var("GEMINI_MODEL").unwrap_or_else(|_| "gemini-3.5-flash-lite".into());
        println!("🧠 upgrading facts with {model}");
        tokio::spawn(llm_worker(state.clone(), LlmCfg { url: GEMINI_URL.into(), key, model }));
    }

    // Background harvester: the built-in seeds first, then every genus Wikipedia lists, in random order.
    // Only real fetches are paced; already-stored names are skipped instantly.
    let bg_state = state.clone();
    tokio::spawn(async move {
        let mut fetched = 0usize;
        loop {
            let mut discovered = match genera::fetch(&bg_state).await {
                Ok(list) => {
                    println!("🦕 discovered {} dinosaur genera on Wikipedia", list.len());
                    list
                }
                Err(e) => {
                    eprintln!("🦕 genus discovery failed ({e}); falling back to the built-in seed list");
                    Vec::new()
                }
            };
            discovered.retain(|n| canonical_name(n).is_ok() && !DINO_POOL.contains(&n.as_str()));
            discovered.shuffle(&mut rand::thread_rng());
            let order: Vec<String> = DINO_POOL.iter().map(|s| s.to_string()).chain(discovered).collect();

            for name in order {
                let Ok(key) = canonical_name(&name) else { continue };
                if bg_state.db.contains(&key).unwrap_or(false) {
                    continue;
                }
                // A visitor may have cached it already, but only this pass stores it.
                bg_state.dino_cache.invalidate(&key).await;
                let _ = get_or_harvest_dino(&name, &bg_state, true).await;
                fetched += 1;
                tokio::time::sleep(Duration::from_secs(if fetched <= 5 { 2 } else { 45 })).await;
            }
            // Pass complete: wait before re-reading the list so a fully cached pass can't spin.
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });

    // Per-client rate limiter: 3 req/s sustained, 40 burst. Behind a proxy, set CLIENT_IP_HEADER
    // (e.g. CF-Connecting-IP) so clients are keyed by their real address instead of the proxy's.
    let client_ip_header = std::env::var("CLIENT_IP_HEADER").ok();
    let gov = Arc::new(
        GovernorConfigBuilder::default()
            .key_extractor(limiter::ClientIp::new(client_ip_header.as_deref()))
            // per_second(n) is the refill *interval* in seconds, so per_second(3) meant 1 request / 3 s.
            .per_millisecond(333)
            .burst_size(40)
            .finish()
            .unwrap(),
    );

    let app = router(state).layer(GovernorLayer { config: gov });

    let bind_addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let listener = tokio::net::TcpListener::bind(&bind_addr).await.unwrap();
    println!("🦖 Dino Trivia API listening on http://{}", bind_addr);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .unwrap();
}

// Fills the cache and the pool from the database, so a restart needs neither Wikipedia nor the LLM again.
async fn restore(state: &AppState) -> rusqlite::Result<usize> {
    let stored = state.db.load()?;
    let count = stored.len();
    for dino in stored {
        let pool_len = state.reservoir.replace_dino(&dino.title, &dino.facts);
        state.stats.set_facts(pool_len as u64);
        state.dino_cache.insert(dino.key, Arc::new(dino.facts)).await;
    }
    Ok(count)
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(random_trivia_handler))
        .route("/stats", get(stats_handler))
        .route("/robots.txt", get(|| static_file("text/plain; charset=utf-8", include_str!("assets/robots.txt"))))
        .route("/llms.txt", get(|| static_file("text/plain; charset=utf-8", include_str!("assets/llms.txt"))))
        .route("/favicon.svg", get(|| static_file("image/svg+xml", include_str!("assets/favicon.svg"))))
        .route("/og.png", get(|| static_file("image/png", include_bytes!("assets/og.png").as_slice())))
        .route("/favicon.ico", get(|| async { Redirect::permanent("/favicon.svg") }))
        .route("/sitemap.xml", get(sitemap))
        .route("/{dino}", get(specific_dino_handler))
        .with_state(state)
}

async fn static_file(content_type: &'static str, body: impl IntoResponse) -> Response {
    (
        [(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "public, max-age=86400")],
        body,
    )
        .into_response()
}

// ponytail: only the built-in seeds, which are always cached; listing all 1,400 genera would make
// every crawl trigger fresh Wikipedia fetches.
async fn sitemap() -> Response {
    let urls: String = std::iter::once(String::new())
        .chain(DINO_POOL.iter().map(|d| d.to_string()))
        .map(|p| format!("<url><loc>{}/{p}</loc></url>", render::SITE))
        .collect();
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">{urls}</urlset>"#
    );
    static_file("application/xml", xml).await
}

// --- HTTP Handlers ---

async fn random_trivia_handler(
    headers: HeaderMap,
    Query(params): Query<Params>,
    State(state): State<AppState>,
) -> Response {
    state.stats.rec_req();
    match state.reservoir.random() {
        Some(fact) => render_fact(&fact, &headers, &params, true),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Warming up fossil beds...\n",
        )
            .into_response(),
    }
}

async fn specific_dino_handler(
    Path(dino): Path<String>,
    headers: HeaderMap,
    Query(params): Query<Params>,
    State(state): State<AppState>,
) -> Response {
    state.stats.rec_req();
    match get_or_harvest_dino(&dino, &state, false).await {
        Ok(facts) => {
            // A permalink whose fact was since replaced (e.g. by the LLM) falls back to a random one.
            let pinned = params.fact.as_deref().and_then(|id| facts.iter().find(|f| render::fact_id(f) == id));
            if let Some(chosen) = pinned.or_else(|| facts.choose(&mut rand::thread_rng())) {
                render_fact(chosen, &headers, &params, false)
            } else {
                (
                    StatusCode::NOT_FOUND,
                    "No short facts extracted for this dinosaur.\n",
                )
                    .into_response()
            }
        }
        Err(msg) => (StatusCode::NOT_FOUND, format!("🦖 {}\n", msg)).into_response(),
    }
}

// --- Wikipedia Extraction & Trivia Heuristics ---

// Validates a visitor- or harvester-supplied name and returns Wikipedia's casing ("tyrannosaurus" -> "Tyrannosaurus").
fn canonical_name(raw: &str) -> Result<String, String> {
    let clean = raw.trim().replace(' ', "_").to_lowercase();
    if clean.is_empty() || clean.len() > 60 || !clean.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err("Invalid dinosaur name.".into());
    }
    let mut chars = clean.chars();
    Ok(chars.next().unwrap().to_uppercase().collect::<String>() + chars.as_str())
}

// `listed` marks names from our own genus list. Only those are stored: visitors can ask for any article that
// mentions dinosaurs, and those must not grow the database or the LLM backlog.
async fn get_or_harvest_dino(
    raw_name: &str,
    state: &AppState,
    listed: bool,
) -> Result<Arc<Vec<TriviaFact>>, String> {
    let canonical = canonical_name(raw_name)?;

    state
        .dino_cache
        .try_get_with(canonical.clone(), async {
            let _permit = state
                .wiki_sem
                .acquire()
                .await
                .map_err(|_| "Semaphore closed")?;
            tokio::time::sleep(Duration::from_millis(350)).await;
            state.stats.rec_wiki();

            let url = format!(
                "https://en.wikipedia.org/w/api.php?action=query&prop=extracts&explaintext=1&redirects=1&format=json&titles={}",
                canonical
            );

            let resp: serde_json::Value = state
                .http
                .get(&url)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            let pages = resp["query"]["pages"]
                .as_object()
                .ok_or("Invalid Wiki response")?;
            let (_, page) = pages.iter().next().ok_or("No page found")?;
            if page.get("missing").is_some() {
                return Err(format!("'{}' not found on Wikipedia.", canonical));
            }

            let title = page["title"].as_str().unwrap_or(&canonical).to_string();
            let extract = page["extract"].as_str().unwrap_or("");

            // Guardrail: verify article is about a dinosaur or prehistoric reptile
            let lower_head = extract.chars().take(1500).collect::<String>().to_lowercase();
            let is_dino = [
                "dinosaur",
                "theropod",
                "sauropod",
                "ceratops",
                "jurassic",
                "cretaceous",
                "triassic",
                "ornithischian",
            ]
            .iter()
            .any(|k| lower_head.contains(k));

            if !is_dino {
                return Err(format!("'{}' does not appear to be a dinosaur.", title));
            }

            let facts = extract_trivia_nuggets(&title, extract);
            if facts.is_empty() {
                return Err("Could not extract trivia sentences.".into());
            }

            println!("🦕 {}: {} facts harvested", title, facts.len());
            publish(state, &canonical, &title, &facts, extract, listed);
            Ok(Arc::new(facts))
        })
        .await
        .map_err(|e| e.to_string())
}

// Replaces this dinosaur's facts in the global pool and, for a listed genus, stores them.
// Heuristic facts serve immediately; the LLM worker upgrades stored ones in the background.
fn publish(state: &AppState, key: &str, title: &str, facts: &[TriviaFact], extract: &str, listed: bool) {
    let pool_len = state.reservoir.replace_dino(title, facts);
    state.stats.set_facts(pool_len as u64);
    if listed {
        if let Err(e) = state.db.save_harvest(key, title, facts, &article_for_llm(extract)) {
            eprintln!("🦕 {title}: could not save facts ({e}); they last until the next restart");
        }
    }
}

async fn stats_handler(State(state): State<AppState>) -> Html<String> {
    let (reqs, wiki_calls, pool_size, hourly) = state.stats.snapshot();
    Html(render::stats_page(reqs, wiki_calls, pool_size, &hourly))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    fn state(facts: Vec<TriviaFact>) -> AppState {
        AppState {
            reservoir: Arc::new(Reservoir::new(facts, 100)),
            dino_cache: Cache::builder().max_capacity(10).build(),
            http: reqwest::Client::new(),
            wiki_sem: Arc::new(Semaphore::new(2)),
            stats: Arc::new(Stats24h::new()),
            db: Arc::new(Db::open(":memory:").unwrap()),
        }
    }

    #[tokio::test]
    async fn only_listed_genera_are_stored_and_queued_for_the_llm() {
        let s = state(vec![]);
        publish(&s, "Cretaceous", "Cretaceous", &[fact("Cretaceous", "Visitor lookup.")], "article", false);
        assert!(!s.db.contains("Cretaceous").unwrap());
        assert!(s.db.next_llm_job().unwrap().is_none());
        publish(&s, "Minmi", "Minmi", &[fact("Minmi", "Listed genus.")], "article", true);
        assert!(s.db.contains("Minmi").unwrap());
        assert_eq!(s.db.next_llm_job().unwrap().unwrap().key, "Minmi");
        assert_eq!(s.stats.snapshot().2, 2, "both are served from the pool");
    }

    #[tokio::test]
    async fn stored_dinos_are_served_after_a_restart_without_hitting_wikipedia() {
        let s = state(vec![]);
        s.db.save_harvest("Ankylosaurus", "Ankylosaurus", &[fact("Ankylosaurus", "Armoured tail club.")], "").unwrap();
        assert_eq!(restore(&s).await.unwrap(), 1);
        for uri in ["/?q", "/ankylosaurus?q"] {
            assert_eq!(get(&s, uri).await.1, "🦖 [Ankylosaurus] Armoured tail club.\n");
        }
        assert_eq!(s.stats.snapshot().1, 0);
    }

    fn fact(dino: &str, text: &str) -> TriviaFact {
        TriviaFact {
            dino: dino.into(),
            category: "Description".into(),
            fact: text.into(),
            wiki_url: format!("https://en.wikipedia.org/wiki/{dino}"),
        }
    }

    async fn get(state: &AppState, uri: &str) -> (StatusCode, String) {
        let resp = router(state.clone())
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn root_serves_from_the_reservoir() {
        let s = state(vec![fact("Tyrannosaurus", "Big teeth.")]);
        let (status, body) = get(&s, "/?q").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "🦖 [Tyrannosaurus] Big teeth.\n");
    }

    // Static routes must win over /{dino}, or they'd be looked up as dinosaur names.
    #[tokio::test]
    async fn discovery_files_are_served() {
        let s = state(vec![]);
        let (status, robots) = get(&s, "/robots.txt").await;
        assert_eq!(status, StatusCode::OK);
        assert!(robots.contains("Sitemap: https://dinofacts.fyi/sitemap.xml"));
        assert!(get(&s, "/llms.txt").await.1.starts_with("# Dino Trivia"));
        let (_, sitemap) = get(&s, "/sitemap.xml").await;
        assert!(sitemap.contains("<loc>https://dinofacts.fyi/</loc>"));
        assert!(sitemap.contains("<loc>https://dinofacts.fyi/Triceratops</loc>"));
        assert_eq!(get(&s, "/favicon.ico").await.0, StatusCode::PERMANENT_REDIRECT);
    }

    #[tokio::test]
    async fn empty_reservoir_is_503() {
        let (status, _) = get(&state(vec![]), "/").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn cached_dino_is_served_without_hitting_wikipedia() {
        let s = state(vec![]);
        let cached = Arc::new(vec![fact("Ankylosaurus", "Armoured tail club.")]);
        s.dino_cache.insert("Ankylosaurus".into(), cached).await;
        let (status, body) = get(&s, "/ankylosaurus?q").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "🦖 [Ankylosaurus] Armoured tail club.\n");
        assert_eq!(s.stats.snapshot().1, 0);
    }

    #[tokio::test]
    async fn permalink_pins_the_exact_fact_and_falls_back_when_gone() {
        let s = state(vec![]);
        let facts: Vec<TriviaFact> = (0..8).map(|n| fact("Ankylosaurus", &format!("Fact number {n}."))).collect();
        let target = facts[5].clone();
        s.dino_cache.insert("Ankylosaurus".into(), Arc::new(facts)).await;
        let uri = format!("{}&q", render::permalink(&target));
        for _ in 0..10 {
            assert_eq!(get(&s, &uri).await.1, "🦖 [Ankylosaurus] Fact number 5.\n");
        }
        let (status, body) = get(&s, "/Ankylosaurus?fact=deadbeef&q").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with("🦖 [Ankylosaurus] Fact number"), "{body}");
    }

    #[tokio::test]
    async fn invalid_names_are_rejected_before_any_network_call() {
        let s = state(vec![]);
        let (status, body) = get(&s, "/bad$name").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("Invalid dinosaur name."), "{body}");
        assert_eq!(s.stats.snapshot().1, 0);
    }

    #[tokio::test]
    async fn stats_page_counts_served_requests() {
        let s = state(vec![fact("Tyrannosaurus", "Big teeth.")]);
        get(&s, "/").await;
        get(&s, "/?format=json").await;
        let (status, body) = get(&s, "/stats").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"24h Trivia Served</div><div class="val">2</div>"#), "{body}");
    }
}
