//! How the SQLite store holds up as the history grows. By hand:
//!
//! ```text
//! cargo test --release -p nixxa-db --test stress -- --ignored --nocapture
//! ```

use std::time::{Duration, Instant};

use nixxa_contracts::{AccountRef, Message, NewSession, Role, Store, Timestamp, WorkspaceInfo};
use nixxa_db::SqliteStore;

fn ms(name: &str, took: Duration) {
    println!("STRESS {name} = {:.3} ms", took.as_secs_f64() * 1e3);
}

fn p99(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() * 99 / 100]
}

/// 50 sessions of 400 messages (20,000 in all, about 1 KiB each), one appended at a time as the
/// controller does, then the reads the UI makes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a stress run, by hand"]
async fn a_long_history() {
    let dir = std::env::temp_dir().join(format!("nixxa-db-stress-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("nixxa.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let filler = "the quick brown fox jumps over the lazy dog and reads src/main.rs again ".repeat(14);
    let (mut first, mut last, mut id) = (Vec::new(), Vec::new(), None);
    let start = Instant::now();
    for s in 0..50_u64 {
        let info = store
            .create_session(NewSession {
                workspace: WorkspaceInfo { name: "demo".into(), root: dir.clone() },
                account: AccountRef::new("scripted", "default"),
                started_at: Timestamp(s),
            })
            .await
            .unwrap();
        for m in 0..400_u64 {
            let role = if m % 2 == 0 { Role::User } else { Role::Agent };
            let message = Message::text(role, format!("needle{s} message {m} {filler}"), Timestamp(m));
            let at = Instant::now();
            store.append_message(&info.id, message).await.unwrap();
            match s {
                0 => first.push(at.elapsed()),
                49 => last.push(at.elapsed()),
                _ => {}
            }
        }
        id = Some(info.id);
    }
    ms("db.append_20000", start.elapsed());
    ms("db.append_p99_first_session", p99(first));
    ms("db.append_p99_last_session", p99(last));
    let at = Instant::now();
    assert_eq!(store.list_sessions().await.unwrap().len(), 50);
    ms("db.list_50_sessions", at.elapsed());
    let at = Instant::now();
    assert_eq!(store.load_session(&id.unwrap()).await.unwrap().messages.len(), 400);
    ms("db.load_400_messages", at.elapsed());
    for (name, query) in [("rare", "needle7"), ("common", "quick brown")] {
        let at = Instant::now();
        let hits = store.search(query).await.unwrap().len();
        ms(&format!("db.search_{name}_{hits}_hits"), at.elapsed());
    }
    drop(store);
    let size: u64 = std::fs::read_dir(&dir).unwrap().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum();
    println!("STRESS db.size_20000_messages = {:.1} MiB", size as f64 / 1048576.0);
    let at = Instant::now();
    let store = SqliteStore::open(&path).await.unwrap();
    ms("db.reopen", at.elapsed());
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
