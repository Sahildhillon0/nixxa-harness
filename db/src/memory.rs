//! Fakes for the db contract.

use std::sync::Mutex;

use async_trait::async_trait;

use nixxa_contracts::{
    AccountUsage, Message, NewSession, SearchHit, SessionInfo, SessionRecord, Store, StoreError, UsageRecord,
};

/// An in-memory [`Store`] fake.
#[derive(Debug, Default)]
pub struct MemoryStore {
    sessions: Mutex<Vec<SessionRecord>>,
    usage: Mutex<Vec<(nixxa_contracts::SessionId, UsageRecord)>>,
}

#[async_trait]
impl Store for MemoryStore {
    async fn create_session(&self, new: NewSession) -> Result<SessionInfo, StoreError> {
        let mut all = self.sessions.lock().unwrap();
        let info = SessionInfo {
            id: nixxa_contracts::SessionId::new(format!("s{}", all.len() + 1)),
            workspace: new.workspace,
            account: new.account,
            started_at: new.started_at,
            first_message: None,
        };
        all.push(SessionRecord { info: info.clone(), messages: vec![], actions: vec![] });
        Ok(info)
    }

    async fn load_session(&self, id: &nixxa_contracts::SessionId) -> Result<SessionRecord, StoreError> {
        let all = self.sessions.lock().unwrap();
        all.iter().find(|s| &s.info.id == id).cloned().ok_or_else(|| StoreError::NotFound(id.clone()))
    }

    async fn append_message(&self, id: &nixxa_contracts::SessionId, message: Message) -> Result<(), StoreError> {
        let mut all = self.sessions.lock().unwrap();
        let session = all.iter_mut().find(|s| &s.info.id == id).ok_or_else(|| StoreError::NotFound(id.clone()))?;
        if let (None, nixxa_contracts::Role::User, nixxa_contracts::Content::Text { text }) =
            (&session.info.first_message, message.role, &message.content)
        {
            session.info.first_message = Some(text.clone());
        }
        session.messages.push(message);
        Ok(())
    }

    async fn append_action(
        &self,
        id: &nixxa_contracts::SessionId,
        record: nixxa_contracts::ActionRecord,
    ) -> Result<(), StoreError> {
        let mut all = self.sessions.lock().unwrap();
        let session = all.iter_mut().find(|s| &s.info.id == id).ok_or_else(|| StoreError::NotFound(id.clone()))?;
        session.actions.push(record);
        Ok(())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        let mut list: Vec<_> = self.sessions.lock().unwrap().iter().map(|s| s.info.clone()).collect();
        list.sort_by_key(|s| std::cmp::Reverse(s.started_at));
        Ok(list)
    }

    async fn search(&self, query: &str) -> Result<Vec<SearchHit>, StoreError> {
        let q = query.to_lowercase();
        let mut hits = vec![];
        for session in self.sessions.lock().unwrap().iter() {
            for message in &session.messages {
                if let nixxa_contracts::Content::Text { text } = &message.content {
                    if text.to_lowercase().contains(&q) {
                        hits.push(SearchHit { session: session.info.id.clone(), snippet: text.clone() });
                    }
                }
            }
        }
        Ok(hits)
    }

    async fn record_usage(&self, id: &nixxa_contracts::SessionId, record: UsageRecord) -> Result<(), StoreError> {
        if !self.sessions.lock().unwrap().iter().any(|s| &s.info.id == id) {
            return Err(StoreError::NotFound(id.clone()));
        }
        self.usage.lock().unwrap().push((id.clone(), record));
        Ok(())
    }

    async fn usage_by_account(&self) -> Result<Vec<AccountUsage>, StoreError> {
        let mut rows: Vec<AccountUsage> = Vec::new();
        for (_, record) in self.usage.lock().unwrap().iter() {
            let i = match rows.iter().position(|r| r.account == record.account) {
                Some(i) => i,
                None => {
                    rows.push(AccountUsage::new(record.account.clone()));
                    rows.len() - 1
                }
            };
            rows[i].add(record.usage.as_ref());
        }
        rows.sort_by_cached_key(|row| row.account.to_string());
        Ok(rows)
    }

    async fn usage_of_session(
        &self,
        id: &nixxa_contracts::SessionId,
    ) -> Result<Vec<nixxa_contracts::AccountUsage>, StoreError> {
        let usage = self.usage.lock().unwrap();
        Ok(nixxa_contracts::AccountUsage::per_account(
            usage.iter().filter(|(session, _)| session == id).map(|(_, record)| record),
        ))
    }
}

#[cfg(test)]
mod tests {
    use nixxa_contracts::conformance::store::run;

    use super::MemoryStore;

    #[tokio::test]
    async fn memory_store_conforms() {
        run(MemoryStore::default).await;
    }
}
