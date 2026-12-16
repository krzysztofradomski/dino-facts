use crate::extract::TriviaFact;
use crate::llm::LlmJob;
use rusqlite::{params, Connection, OptionalExtension, Result};
use std::sync::Mutex;

/// Every harvested dinosaur, kept across restarts. A row whose `llm_article` is set still waits for the LLM.
// ponytail: one connection behind a lock; calls are single-row and the traffic is one harvest per 45 s.
pub struct Db(Mutex<Connection>);

pub struct StoredDino {
    pub key: String,
    pub title: String,
    pub facts: Vec<TriviaFact>,
}

impl Db {
    /// `:memory:` keeps nothing after exit.
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS dinos (
                key TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                facts TEXT NOT NULL,
                llm_article TEXT
            );",
        )?;
        Ok(Self(Mutex::new(conn)))
    }

    pub fn save_harvest(&self, key: &str, title: &str, facts: &[TriviaFact], article: &str) -> Result<()> {
        self.0.lock().unwrap().execute(
            "INSERT OR REPLACE INTO dinos (key, title, facts, llm_article) VALUES (?1, ?2, ?3, ?4)",
            params![key, title, to_json(facts), article],
        )?;
        Ok(())
    }

    pub fn contains(&self, key: &str) -> Result<bool> {
        self.0.lock().unwrap().query_row("SELECT EXISTS (SELECT 1 FROM dinos WHERE key = ?1)", [key], |r| r.get(0))
    }

    /// Ends the LLM step for a dinosaur; `None` keeps the facts it already has.
    pub fn finish_llm(&self, key: &str, facts: Option<&[TriviaFact]>) -> Result<()> {
        self.0.lock().unwrap().execute(
            "UPDATE dinos SET facts = COALESCE(?2, facts), llm_article = NULL WHERE key = ?1",
            params![key, facts.map(to_json)],
        )?;
        Ok(())
    }

    /// The oldest dinosaur still waiting for the LLM.
    pub fn next_llm_job(&self) -> Result<Option<LlmJob>> {
        self.0
            .lock()
            .unwrap()
            .query_row(
                "SELECT key, title, llm_article FROM dinos WHERE llm_article IS NOT NULL ORDER BY rowid LIMIT 1",
                [],
                |r| Ok(LlmJob { key: r.get(0)?, title: r.get(1)?, extract: r.get(2)? }),
            )
            .optional()
    }

    pub fn load(&self) -> Result<Vec<StoredDino>> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key, title, facts FROM dinos")?;
        let rows = stmt.query_map([], |r| {
            let json: String = r.get(2)?;
            let facts = serde_json::from_str(&json)
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e)))?;
            Ok(StoredDino { key: r.get(0)?, title: r.get(1)?, facts })
        })?;
        rows.collect()
    }
}

fn to_json(facts: &[TriviaFact]) -> String {
    serde_json::to_string(facts).expect("facts are plain strings")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(text: &str) -> TriviaFact {
        TriviaFact { dino: "A".into(), category: "c".into(), fact: text.into(), wiki_url: String::new() }
    }

    fn texts(db: &Db) -> Vec<String> {
        db.load().unwrap().into_iter().flat_map(|d| d.facts).map(|f| f.fact).collect()
    }

    #[test]
    fn facts_and_unfinished_llm_jobs_survive_a_restart() {
        let path = std::env::temp_dir().join(format!("dino-facts-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let open = || Db::open(path.to_str().unwrap()).unwrap();
        open().save_harvest("A", "A title", &[fact("one")], "article").unwrap();

        let db = open();
        let stored = db.load().unwrap();
        assert_eq!((stored[0].key.as_str(), stored[0].title.as_str()), ("A", "A title"));
        assert_eq!(texts(&db), ["one"]);
        assert_eq!(db.next_llm_job().unwrap().unwrap().extract, "article");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn each_dinosaur_goes_through_the_llm_once_in_harvest_order() {
        let db = Db::open(":memory:").unwrap();
        db.save_harvest("B", "B", &[fact("b")], "article b").unwrap();
        db.save_harvest("A", "A", &[fact("a")], "article a").unwrap();

        assert_eq!(db.next_llm_job().unwrap().unwrap().key, "B");
        db.finish_llm("B", Some(&[fact("b from llm")])).unwrap();
        assert_eq!(db.next_llm_job().unwrap().unwrap().key, "A");
        db.finish_llm("A", None).unwrap();
        assert!(db.next_llm_job().unwrap().is_none());

        let mut all = texts(&db);
        all.sort();
        assert_eq!(all, ["a", "b from llm"]);
    }
}
