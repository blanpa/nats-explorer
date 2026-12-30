//! What is recorded belongs to a connection by its id, and an account may be
//! narrowed to connections by their name. The name a connection was last
//! opened under therefore stays known after it is closed, in the database also
//! after a restart: opening the id again under another name must not hand its
//! history to somebody it was hidden from.

use std::sync::Arc;

use super::History;
use super::db::Db;

/// Whose a connection id is.
#[derive(Debug, PartialEq)]
pub enum Owner {
    /// Nothing was recorded under it.
    Nobody,
    /// The name it was last opened under.
    Name(String),
    /// Messages from before names were kept.
    Unnamed,
}

impl History {
    pub fn owner(&self, conn: &str) -> Result<Owner, String> {
        if let Some(name) = self.owners.lock().get(conn) {
            return Ok(Owner::Name(name.clone()));
        }
        let from_db = self.db().map(|db| db.owner(conn)).transpose();
        from_db
            .map(|o| o.unwrap_or(Owner::Nobody))
            .map_err(|e| e.to_string())
    }

    /// Notes the name a connection is about to be opened under, unless `may`
    /// refuses the owner it had until now.
    pub fn claim(
        &self,
        conn: &str,
        name: &str,
        may: impl Fn(Owner) -> bool,
    ) -> Result<bool, String> {
        let _one_at_a_time = self.claiming.lock();
        if !may(self.owner(conn)?) {
            return Ok(false);
        }
        self.owners.lock().insert(conn.into(), name.into());
        if let Some(db) = self.db() {
            save(&db, conn, name);
        }
        Ok(true)
    }

    pub(super) fn set_db(&self, db: Option<Arc<Db>>) -> Option<Arc<Db>> {
        let _one_at_a_time = self.claiming.lock();
        if let Some(db) = &db {
            for (conn, name) in self.owners.lock().iter() {
                save(db, conn, name);
            }
        }
        std::mem::replace(&mut *self.db.write(), db)
    }
}

fn save(db: &Db, conn: &str, name: &str) {
    if let Err(e) = db.save_owner(conn, name) {
        crate::log!("history db: the name of connection {conn}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_record;
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_name_outlives_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Db::open(dir.path().join("h.db"), Duration::ZERO).unwrap();
        let h = History::new(0);
        assert_eq!(h.owner("p1"), Ok(Owner::Nobody));
        assert_eq!(h.claim("p1", "prod", |_| true), Ok(true));
        // Named before the database was switched on.
        h.set_db(Some(open()));
        h.append(&"old".into(), test_record("a", "x", 1, 1));
        h.set_db(None).unwrap().close();

        let h = History::new(0);
        h.set_db(Some(open()));
        assert_eq!(h.owner("p1"), Ok(Owner::Name("prod".into())));
        assert_eq!(h.owner("old"), Ok(Owner::Unnamed));
        assert_eq!(h.claim("p1", "lab", |o| o == Owner::Nobody), Ok(false));
        assert_eq!(h.owner("p1"), Ok(Owner::Name("prod".into())));
    }
}
