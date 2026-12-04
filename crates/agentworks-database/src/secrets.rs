//! Session secrets: sealed values and their assignments to sessions. Values arrive and
//! leave sealed; encryption, validation and assignment rules are in agentworks-secrets.
//!
//! Service credentials live in their own table, keyed by the part of Agentworks that
//! owns them (for example `octobot:<server>`). No assignment can reference that table,
//! so they are never listed to, assigned to or released for a session.
use crate::Store;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

/// A stored secret. `sealed` is nonce‖ciphertext‖tag.
pub struct SealedSecret {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Value length in bytes.
    pub length: i64,
    pub created: i64,
    pub updated: i64,
    pub sealed: Vec<u8>,
}
/// A sealed value as (nonce, ciphertext‖tag) and its plaintext length.
pub struct SealedValue<'a> {
    pub nonce: &'a [u8],
    pub body: &'a [u8],
    pub length: usize,
}
/// One secret granted to one session. Policies are stored as their names.
#[derive(Clone, PartialEq, Debug)]
pub struct SecretAssignment {
    pub secret_id: String,
    pub name: String,
    pub delivery: String,
    pub delegation: String,
    pub approval: String,
    /// `human` or the delegating session's ID.
    pub origin: String,
}
/// What to assign; the origin is kept for a secret that was already assigned.
#[derive(Clone, Copy)]
pub struct SecretGrant<'a> {
    pub secret_id: &'a str,
    pub delivery: &'a str,
    pub delegation: &'a str,
    pub approval: &'a str,
}

/// Seals a new value for the current row: (nonce, ciphertext‖tag, plaintext length).
pub type Seal<'a, E> = &'a dyn Fn(&SealedSecret) -> Result<(Vec<u8>, Vec<u8>, usize), E>;
/// A session's assignments before and after a change.
pub type Replaced = (Vec<SecretAssignment>, Vec<SecretAssignment>);

const COLUMNS: &str = "id,name,description,nonce,value,length,created,updated";
fn row(r: &rusqlite::Row) -> rusqlite::Result<SealedSecret> {
    let mut sealed: Vec<u8> = r.get(3)?;
    sealed.extend_from_slice(&r.get::<_, Vec<u8>>(4)?);
    Ok(SealedSecret {
        id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        sealed,
        length: r.get(5)?,
        created: r.get(6)?,
        updated: r.get(7)?,
    })
}
fn find(db: &Connection, column: &str, key: &str) -> rusqlite::Result<Option<SealedSecret>> {
    db.query_row(
        &format!("SELECT {COLUMNS} FROM secrets WHERE {column}=?1"),
        [key],
        row,
    )
    .optional()
}
fn audit(db: &Connection, action: &str, name: &str, now: i64) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO agent_audit(actor,action,target,outcome,created) VALUES ('human',?1,?2,'ok',?3)",
        params![action, format!("secret:{name}"), now],
    )
}
fn service_audit(db: &Connection, action: &str, owner: &str, now: i64) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO agent_audit(actor,action,target,outcome,created) VALUES ('human',?1,?2,'ok',?3)",
        params![action, format!("service:{owner}"), now],
    )
}
fn assignments(db: &Connection, session: &str) -> rusqlite::Result<Vec<SecretAssignment>> {
    db.prepare("SELECT a.secret_id,s.name,a.delivery,a.delegation,a.approval,a.origin FROM session_secrets a JOIN secrets s ON s.id=a.secret_id WHERE a.session_id=?1 ORDER BY s.name")?
        .query_map([session], |r| {
            Ok(SecretAssignment {
                secret_id: r.get(0)?,
                name: r.get(1)?,
                delivery: r.get(2)?,
                delegation: r.get(3)?,
                approval: r.get(4)?,
                origin: r.get(5)?,
            })
        })?
        .collect()
}

/// Grants secrets, each with its origin, to a session that has none of them yet. Fails,
/// so the caller's transaction rolls back, when a secret no longer exists.
pub(crate) fn grant(
    db: &Connection,
    session: &str,
    grants: &[(&str, SecretGrant<'_>)],
    now: i64,
) -> rusqlite::Result<()> {
    for (origin, grant) in grants {
        if find(db, "id", grant.secret_id)?.is_none() {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        db.execute(
            "INSERT INTO session_secrets(session_id,secret_id,delivery,delegation,approval,origin,created) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![session, grant.secret_id, grant.delivery, grant.delegation, grant.approval, origin, now],
        )?;
    }
    let mut origins: Vec<&str> = grants.iter().map(|(origin, _)| *origin).collect();
    origins.sort();
    origins.dedup();
    if !origins.is_empty() {
        let held = assignments(db, session)?;
        for origin in origins {
            audit_delegation(db, origin, session, &held, now)?;
        }
    }
    Ok(())
}
fn audit_delegation(
    db: &Connection,
    origin: &str,
    session: &str,
    now_held: &[SecretAssignment],
    now: i64,
) -> rusqlite::Result<usize> {
    let names: Vec<&str> = now_held
        .iter()
        .filter(|a| a.origin == origin)
        .map(|a| a.name.as_str())
        .collect();
    db.execute(
        "INSERT INTO agent_audit(actor,action,target,outcome,created) VALUES (?1,'secrets.delegate',?2,?3,?4)",
        params![origin, session, names.join(","), now],
    )
}
/// Whether a delegated copy is still covered by what its giver (if any) holds now.
pub type Covered<'a> = &'a dyn Fn(Option<&SecretAssignment>, &SecretAssignment) -> bool;
/// Sessions that lost delegated copies, each with its assignments before.
pub type Revoked = Vec<(String, Vec<SecretAssignment>)>;

/// Revokes, inside the caller's transaction, delegated copies their giver no longer
/// covers, starting from the sessions in `changed` and following the chain: a revoked
/// copy also revokes what its holder passed on. Run in the same transaction as the
/// change that caused it, so no reader ever sees a copy its giver no longer covers.
fn revoke_in(
    db: &Connection,
    changed: &[String],
    covered: Covered<'_>,
    now: i64,
) -> rusqlite::Result<Revoked> {
    let mut affected: Revoked = Vec::new();
    let mut pending: Vec<String> = changed.to_vec();
    while let Some(giver) = pending.pop() {
        let held = assignments(db, &giver)?;
        let holders: Vec<String> = db
            .prepare("SELECT DISTINCT session_id FROM session_secrets WHERE origin=?1")?
            .query_map([&giver], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for holder in holders {
            let copies = assignments(db, &holder)?;
            let revoked: Vec<&SecretAssignment> = copies
                .iter()
                .filter(|copy| copy.origin == giver)
                .filter(|copy| {
                    let source = held.iter().find(|h| h.secret_id == copy.secret_id);
                    !covered(source, copy)
                })
                .collect();
            if revoked.is_empty() {
                continue;
            }
            for copy in &revoked {
                db.execute(
                    "DELETE FROM session_secrets WHERE session_id=?1 AND secret_id=?2",
                    params![holder, copy.secret_id],
                )?;
                db.execute(
                    "INSERT INTO agent_audit(actor,action,target,outcome,created) VALUES (?1,'secrets.revoke',?2,?3,?4)",
                    params![giver, holder, copy.name, now],
                )?;
            }
            if !affected.iter().any(|(id, _)| *id == holder) {
                affected.push((holder.clone(), copies.clone()));
            }
            pending.push(holder);
        }
    }
    Ok(affected)
}

/// `revoke_in` for a session deleted in the caller's transaction.
pub(crate) fn revoke_deleted(
    db: &Connection,
    id: &str,
    covered: Covered<'_>,
    now: i64,
) -> rusqlite::Result<Revoked> {
    revoke_in(db, &[id.to_owned()], covered, now)
}

/// The outcome of `share_secrets`.
pub enum Shared {
    /// The session's assignments before and after, and the copies that revoked.
    Done(Replaced, Revoked),
    /// A secret is already assigned to the session by the user or another session.
    Taken(String),
    /// A secret no longer exists.
    Missing,
}

impl Store {
    /// A service credential as nonce‖ciphertext‖tag.
    pub fn service_credential(&self, owner: &str) -> rusqlite::Result<Option<Vec<u8>>> {
        self.connection
            .query_row(
                "SELECT nonce,value FROM service_credentials WHERE owner=?1",
                [owner],
                |r| {
                    let mut sealed: Vec<u8> = r.get(0)?;
                    sealed.extend(r.get::<_, Vec<u8>>(1)?);
                    Ok(sealed)
                },
            )
            .optional()
    }
    /// Owners of the stored service credentials that start with `prefix`.
    pub fn service_credential_owners(&self, prefix: &str) -> rusqlite::Result<Vec<String>> {
        self.connection
            .prepare("SELECT owner FROM service_credentials WHERE substr(owner,1,length(?1))=?1 ORDER BY owner")?
            .query_map([prefix], |r| r.get(0))?
            .collect()
    }
    /// Stores or replaces a service credential, with its audit record.
    pub fn set_service_credential(
        &mut self,
        owner: &str,
        value: &SealedValue<'_>,
        now: i64,
    ) -> rusqlite::Result<()> {
        let tx = self.connection.transaction()?;
        tx.execute(
            "INSERT INTO service_credentials(owner,nonce,value,length,created,updated) VALUES (?1,?2,?3,?4,?5,?5)
             ON CONFLICT(owner) DO UPDATE SET nonce=excluded.nonce,value=excluded.value,length=excluded.length,updated=excluded.updated",
            params![owner, value.nonce, value.body, value.length as i64, now],
        )?;
        service_audit(&tx, "service.set", owner, now)?;
        tx.commit()
    }
    /// Deletes a service credential and records the audit. False when it did not exist.
    pub fn delete_service_credential(&mut self, owner: &str, now: i64) -> rusqlite::Result<bool> {
        let tx = self.connection.transaction()?;
        if tx.execute("DELETE FROM service_credentials WHERE owner=?1", [owner])? == 0 {
            return Ok(false);
        }
        service_audit(&tx, "service.delete", owner, now)?;
        tx.commit()?;
        Ok(true)
    }
    /// As `reseal_secrets`, for service credentials: `reseal` gets each owner and sealed
    /// value. Runs in one transaction.
    pub fn reseal_service_credentials<E: From<rusqlite::Error>>(
        &mut self,
        reseal: impl Fn(&str, &[u8]) -> Result<Option<(Vec<u8>, Vec<u8>)>, E>,
    ) -> Result<usize, E> {
        let tx = self.connection.transaction()?;
        let rows: Vec<(String, Vec<u8>)> = tx
            .prepare("SELECT owner,nonce,value FROM service_credentials")?
            .query_map([], |r| {
                let mut sealed: Vec<u8> = r.get(1)?;
                sealed.extend(r.get::<_, Vec<u8>>(2)?);
                Ok((r.get(0)?, sealed))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut changed = 0;
        for (owner, sealed) in &rows {
            if let Some((nonce, body)) = reseal(owner, sealed)? {
                tx.execute(
                    "UPDATE service_credentials SET nonce=?2,value=?3 WHERE owner=?1",
                    params![owner, nonce, body],
                )?;
                changed += 1;
            }
        }
        tx.commit()?;
        Ok(changed)
    }
    /// Makes `grants` exactly the secrets `origin` has passed to `session`: its other
    /// earlier grants there are removed. Never replaces an assignment made by the user or
    /// another session.
    pub fn share_secrets(
        &mut self,
        session: &str,
        origin: &str,
        grants: &[SecretGrant<'_>],
        now: i64,
        covered: Covered<'_>,
    ) -> rusqlite::Result<Shared> {
        let tx = self.connection.transaction()?;
        let before = assignments(&tx, session)?;
        for grant in grants {
            if find(&tx, "id", grant.secret_id)?.is_none() {
                return Ok(Shared::Missing);
            }
            if let Some(held) = before
                .iter()
                .find(|b| b.secret_id == grant.secret_id && b.origin != origin)
            {
                return Ok(Shared::Taken(held.name.clone()));
            }
        }
        tx.execute(
            "DELETE FROM session_secrets WHERE session_id=?1 AND origin=?2",
            params![session, origin],
        )?;
        for grant in grants {
            tx.execute(
                "INSERT INTO session_secrets(session_id,secret_id,delivery,delegation,approval,origin,created) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![session, grant.secret_id, grant.delivery, grant.delegation, grant.approval, origin, now],
            )?;
        }
        let after = assignments(&tx, session)?;
        // Names only, never values: each withdrawn grant, then the ones granted or changed.
        for withdrawn in before
            .iter()
            .filter(|b| b.origin == origin && !after.iter().any(|a| a.secret_id == b.secret_id))
        {
            tx.execute(
                "INSERT INTO agent_audit(actor,action,target,outcome,created) VALUES (?1,'secrets.revoke',?2,?3,?4)",
                params![origin, session, withdrawn.name, now],
            )?;
        }
        let granted: Vec<&str> = after
            .iter()
            .filter(|a| a.origin == origin && !before.contains(a))
            .map(|a| a.name.as_str())
            .collect();
        if !granted.is_empty() {
            tx.execute(
                "INSERT INTO agent_audit(actor,action,target,outcome,created) VALUES (?1,'secrets.delegate',?2,?3,?4)",
                params![origin, session, granted.join(","), now],
            )?;
        }
        // What this session passed on of what it no longer holds goes in the same commit.
        let revoked = revoke_in(&tx, &[session.to_owned()], covered, now)?;
        tx.commit()?;
        Ok(Shared::Done((before, after), revoked))
    }
    /// Revokes delegated copies their giver no longer covers, following the chain: a
    /// revoked copy also revokes what its holder passed on. `changed` are the sessions
    /// whose assignments just changed (or that were deleted). Returns each affected
    /// session with its assignments before.
    pub fn revoke_uncovered(
        &mut self,
        changed: &[String],
        covered: Covered<'_>,
        now: i64,
    ) -> rusqlite::Result<Revoked> {
        let tx = self.connection.transaction()?;
        let affected = revoke_in(&tx, changed, covered, now)?;
        tx.commit()?;
        Ok(affected)
    }
    /// Every secret, by name.
    pub fn secrets(&self) -> rusqlite::Result<Vec<SealedSecret>> {
        self.connection
            .prepare(&format!("SELECT {COLUMNS} FROM secrets ORDER BY name"))?
            .query_map([], row)?
            .collect()
    }
    pub fn secret(&self, id: &str) -> rusqlite::Result<Option<SealedSecret>> {
        find(&self.connection, "id", id)
    }
    pub fn secret_named(&self, name: &str) -> rusqlite::Result<Option<SealedSecret>> {
        find(&self.connection, "name", name)
    }
    /// The number of sessions each secret is assigned to, by secret ID.
    pub fn secret_session_counts(&self) -> rusqlite::Result<HashMap<String, i64>> {
        self.connection
            .prepare("SELECT secret_id,count(*) FROM session_secrets GROUP BY secret_id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }
    /// Adds a secret and its audit record. `None` when the name is taken.
    pub fn create_secret(
        &mut self,
        id: &str,
        name: &str,
        description: &str,
        value: &SealedValue<'_>,
        now: i64,
    ) -> rusqlite::Result<Option<SealedSecret>> {
        let tx = self.connection.transaction()?;
        if find(&tx, "name", name)?.is_some() {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO secrets(id,name,description,nonce,value,length,created,updated) VALUES (?1,?2,?3,?4,?5,?6,?7,?7)",
            params![id, name, description, value.nonce, value.body, value.length as i64, now],
        )?;
        audit(&tx, "secret.create", name, now)?;
        let saved = find(&tx, "id", id)?;
        tx.commit()?;
        Ok(saved)
    }
    /// Changes a secret's description and/or value, auditing each. `value` seals the
    /// new value for the current row, which it receives. `None` when the secret is gone.
    pub fn update_secret<E: From<rusqlite::Error>>(
        &mut self,
        id: &str,
        description: Option<&str>,
        value: Option<Seal<'_, E>>,
        now: i64,
    ) -> Result<Option<SealedSecret>, E> {
        let tx = self.connection.transaction()?;
        let Some(current) = find(&tx, "id", id)? else {
            return Ok(None);
        };
        if let Some(description) = description {
            tx.execute(
                "UPDATE secrets SET description=?2,updated=?3 WHERE id=?1",
                params![id, description, now],
            )?;
            audit(&tx, "secret.update", &current.name, now)?;
        }
        if let Some(seal) = value {
            let (nonce, body, length) = seal(&current)?;
            tx.execute(
                "UPDATE secrets SET nonce=?2,value=?3,length=?4,updated=?5 WHERE id=?1",
                params![id, nonce, body, length as i64, now],
            )?;
            audit(&tx, "secret.value", &current.name, now)?;
        }
        let saved = find(&tx, "id", id)?;
        tx.commit()?;
        Ok(saved)
    }
    /// Replaces every value `reseal` returns a new (nonce, ciphertext‖tag) for, in one
    /// transaction, and returns how many changed. Used when the data key is replaced;
    /// `updated` is left alone because the values themselves do not change.
    pub fn reseal_secrets<E: From<rusqlite::Error>>(
        &mut self,
        reseal: impl Fn(&SealedSecret) -> Result<Option<(Vec<u8>, Vec<u8>)>, E>,
    ) -> Result<usize, E> {
        let tx = self.connection.transaction()?;
        let secrets: Vec<SealedSecret> = tx
            .prepare(&format!("SELECT {COLUMNS} FROM secrets"))?
            .query_map([], row)?
            .collect::<rusqlite::Result<_>>()?;
        let mut changed = 0;
        for secret in &secrets {
            if let Some((nonce, body)) = reseal(secret)? {
                tx.execute(
                    "UPDATE secrets SET nonce=?2,value=?3 WHERE id=?1",
                    params![secret.id, nonce, body],
                )?;
                changed += 1;
            }
        }
        tx.commit()?;
        Ok(changed)
    }
    /// Deletes a secret, its assignments (by cascade) and records the audit. False when
    /// it did not exist.
    pub fn delete_secret(&mut self, id: &str, now: i64) -> rusqlite::Result<bool> {
        let tx = self.connection.transaction()?;
        let Some(current) = find(&tx, "id", id)? else {
            return Ok(false);
        };
        tx.execute("DELETE FROM secrets WHERE id=?1", [id])?;
        audit(&tx, "secret.delete", &current.name, now)?;
        tx.commit()?;
        Ok(true)
    }
    /// A session's assignments, by secret name.
    pub fn secret_assignments(&self, session: &str) -> rusqlite::Result<Vec<SecretAssignment>> {
        assignments(&self.connection, session)
    }
    /// A session's assignments with their sealed values, read in one statement so
    /// authorization and the value it releases come from the same state.
    pub fn assigned_secrets(
        &self,
        session: &str,
    ) -> rusqlite::Result<Vec<(SecretAssignment, SealedSecret)>> {
        self.connection
            .prepare("SELECT s.id,s.name,s.description,s.nonce,s.value,s.length,s.created,s.updated,a.delivery,a.delegation,a.approval,a.origin FROM session_secrets a JOIN secrets s ON s.id=a.secret_id WHERE a.session_id=?1 ORDER BY s.name")?
            .query_map([session], |r| {
                let secret = row(r)?;
                Ok((
                    SecretAssignment {
                        secret_id: secret.id.clone(),
                        name: secret.name.clone(),
                        delivery: r.get(8)?,
                        delegation: r.get(9)?,
                        approval: r.get(10)?,
                        origin: r.get(11)?,
                    },
                    secret,
                ))
            })?
            .collect()
    }
    /// Replaces a session's assignments and returns them (before, after). Retained
    /// secrets keep their origin; new ones get `origin`. When `summary` of the
    /// assignments changes, `summary` of the result is audited as `secrets`. `None`, with
    /// nothing changed, when a granted secret no longer exists.
    pub fn replace_secret_assignments(
        &mut self,
        session: &str,
        grants: &[SecretGrant<'_>],
        origin: &str,
        now: i64,
        summary: impl Fn(&[SecretAssignment]) -> Vec<String>,
        covered: Covered<'_>,
    ) -> rusqlite::Result<Option<(Replaced, Revoked)>> {
        let tx = self.connection.transaction()?;
        let before = assignments(&tx, session)?;
        tx.execute("DELETE FROM session_secrets WHERE session_id=?1", [session])?;
        for grant in grants {
            if find(&tx, "id", grant.secret_id)?.is_none() {
                return Ok(None);
            }
            // A grant kept with the same terms keeps its origin; changing the terms
            // makes it the caller's own.
            let origin = before
                .iter()
                .find(|b| {
                    b.secret_id == grant.secret_id
                        && b.delivery == grant.delivery
                        && b.delegation == grant.delegation
                        && b.approval == grant.approval
                })
                .map_or(origin, |b| b.origin.as_str());
            tx.execute(
                "INSERT INTO session_secrets(session_id,secret_id,delivery,delegation,approval,origin,created) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![session, grant.secret_id, grant.delivery, grant.delegation, grant.approval, origin, now],
            )?;
        }
        let after = assignments(&tx, session)?;
        if summary(&before) != summary(&after) {
            tx.execute(
                "INSERT INTO agent_audit(actor,action,target,outcome,created) VALUES ('human','secrets',?1,?2,?3)",
                params![session, summary(&after).join(", "), now],
            )?;
        }
        // Copies this session passed on that it no longer covers go in the same commit.
        let revoked = revoke_in(&tx, &[session.to_owned()], covered, now)?;
        tx.commit()?;
        Ok(Some(((before, after), revoked)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(bytes: &'static [u8]) -> SealedValue<'static> {
        SealedValue {
            nonce: &bytes[..2],
            body: &bytes[2..],
            length: bytes.len(),
        }
    }
    fn grant<'a>(id: &'a str, delivery: &'a str) -> SecretGrant<'a> {
        SecretGrant {
            secret_id: id,
            delivery,
            delegation: "restricted",
            approval: "none",
        }
    }
    fn audits(db: &Store) -> Vec<(String, String)> {
        db.connection
            .prepare("SELECT action,target FROM agent_audit ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn service_credentials_are_kept_apart_from_session_secrets() {
        let mut db = Store::memory().unwrap();
        db.set_service_credential("octobot:a", &value(b"nnkey"), 1)
            .unwrap();
        db.set_service_credential("octobot:b", &value(b"nnold"), 1)
            .unwrap();
        db.set_service_credential("octobot:b", &value(b"nnnew"), 2)
            .unwrap();
        db.set_service_credential("provider:x", &value(b"nnapi"), 2)
            .unwrap();
        assert_eq!(
            db.service_credential("octobot:b").unwrap().unwrap(),
            b"nnnew"
        );
        assert_eq!(db.service_credential("octobot:c").unwrap(), None);
        assert_eq!(
            db.service_credential_owners("octobot:").unwrap(),
            ["octobot:a", "octobot:b"]
        );
        assert!(db.secrets().unwrap().is_empty(), "never listed as a secret");
        let changed = db
            .reseal_service_credentials::<rusqlite::Error>(|owner, sealed| {
                Ok((owner != "provider:x")
                    .then(|| (b"NN".to_vec(), sealed[2..].to_ascii_uppercase())))
            })
            .unwrap();
        assert_eq!(changed, 2);
        assert_eq!(
            db.service_credential("octobot:a").unwrap().unwrap(),
            b"NNKEY"
        );
        assert_eq!(
            db.service_credential("provider:x").unwrap().unwrap(),
            b"nnapi"
        );
        assert!(db.delete_service_credential("octobot:a", 3).unwrap());
        assert!(!db.delete_service_credential("octobot:a", 3).unwrap());
        assert_eq!(
            audits(&db)
                .iter()
                .filter(|(a, _)| a.starts_with("service."))
                .count(),
            5
        );
        assert!(audits(&db).contains(&("service.delete".into(), "service:octobot:a".into())));
    }

    #[test]
    fn secrets_and_assignments_are_saved_audited_and_cascade() {
        let mut db = Store::memory().unwrap();
        db.connection
            .execute_batch("INSERT INTO sessions VALUES ('s','{}','{}');")
            .unwrap();
        let a = db
            .create_secret("1", "B_TOKEN", "b", &value(b"nnbravo"), 1)
            .unwrap()
            .unwrap();
        assert_eq!((a.sealed.as_slice(), a.length), (&b"nnbravo"[..], 7));
        db.create_secret("2", "A_TOKEN", "", &value(b"nnalpha"), 1)
            .unwrap()
            .unwrap();
        assert!(
            db.create_secret("3", "A_TOKEN", "", &value(b"nnx"), 1)
                .unwrap()
                .is_none(),
            "names are unique"
        );
        assert_eq!(
            db.secrets()
                .unwrap()
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["A_TOKEN", "B_TOKEN"]
        );
        let updated = db
            .update_secret::<rusqlite::Error>(
                "1",
                Some("new"),
                Some(&|current: &SealedSecret| {
                    assert_eq!(current.name, "B_TOKEN");
                    Ok((b"mm".to_vec(), b"changed".to_vec(), 7))
                }),
                2,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            (updated.description.as_str(), updated.sealed.as_slice()),
            ("new", &b"mmchanged"[..])
        );

        let summary = |list: &[SecretAssignment]| {
            list.iter()
                .map(|a| format!("{} {}", a.name, a.delivery))
                .collect::<Vec<_>>()
        };
        let ((before, after), _) = db
            .replace_secret_assignments(
                "s",
                &[grant("1", "environment"), grant("2", "tool")],
                "human",
                3,
                summary,
                &|_, _| true,
            )
            .unwrap()
            .unwrap();
        assert!(before.is_empty());
        assert_eq!(summary(&after), ["A_TOKEN tool", "B_TOKEN environment"]);
        assert!(
            db.replace_secret_assignments(
                "s",
                &[grant("missing", "tool")],
                "human",
                4,
                summary,
                &|_, _| true
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            db.secret_assignments("s").unwrap(),
            after,
            "a missing secret changes nothing"
        );
        // Retained secrets with the same terms keep their origin.
        let ((_, kept), _) = db
            .replace_secret_assignments(
                "s",
                &[grant("1", "environment")],
                "other-session",
                5,
                summary,
                &|_, _| true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(kept[0].origin, "human");
        assert_eq!(db.secret_session_counts().unwrap()["1"], 1);
        // Re-sealing replaces values in one transaction; an error changes nothing.
        let fails = db.reseal_secrets(|s| {
            if s.name == "B_TOKEN" {
                Err(rusqlite::Error::InvalidQuery)
            } else {
                Ok(Some((b"xx".to_vec(), b"aborted".to_vec())))
            }
        });
        assert!(fails.is_err());
        assert_eq!(db.secret("2").unwrap().unwrap().sealed, b"nnalpha");
        let changed = db
            .reseal_secrets::<rusqlite::Error>(|s| {
                Ok((s.name == "A_TOKEN").then(|| (b"zz".to_vec(), b"resealed".to_vec())))
            })
            .unwrap();
        assert_eq!(changed, 1);
        let resealed = db.secret("2").unwrap().unwrap();
        assert_eq!(
            (resealed.sealed.as_slice(), resealed.updated),
            (&b"zzresealed"[..], 1)
        );
        let assigned = db.assigned_secrets("s").unwrap();
        assert_eq!(
            assigned.len(),
            1,
            "only assigned secrets, with their values"
        );
        assert_eq!(assigned[0].0, kept[0]);
        assert_eq!(assigned[0].1.sealed, b"mmchanged");
        assert!(db.assigned_secrets("other").unwrap().is_empty());
        assert!(db.delete_secret("1", 6).unwrap());
        assert!(!db.delete_secret("1", 6).unwrap());
        assert!(
            db.secret_assignments("s").unwrap().is_empty(),
            "assignments cascade"
        );
        assert_eq!(
            audits(&db),
            [
                ("secret.create", "secret:B_TOKEN"),
                ("secret.create", "secret:A_TOKEN"),
                ("secret.update", "secret:B_TOKEN"),
                ("secret.value", "secret:B_TOKEN"),
                ("secrets", "s"),
                ("secrets", "s"),
                ("secret.delete", "secret:B_TOKEN"),
            ]
            .map(|(a, t)| (a.to_owned(), t.to_owned()))
        );
    }

    #[test]
    fn shared_copies_follow_their_giver_and_revocation_commits_with_the_change() {
        let mut db = Store::memory().unwrap();
        db.connection
            .execute_batch(
                "INSERT INTO sessions VALUES ('a','{}','{}'),('b','{}','{}'),('c','{}','{}');",
            )
            .unwrap();
        db.create_secret("1", "TOKEN", "", &value(b"nnvalue"), 1)
            .unwrap()
            .unwrap();
        let summary = |list: &[SecretAssignment]| {
            list.iter()
                .map(|a| format!("{} {} {}", a.name, a.delegation, a.origin))
                .collect::<Vec<_>>()
        };
        // Covered means the giver still holds it as passable.
        let covered = |giver: Option<&SecretAssignment>, _: &SecretAssignment| {
            giver.is_some_and(|g| g.delegation == "passable")
        };
        let passable = SecretGrant {
            secret_id: "1",
            delivery: "tool",
            delegation: "passable",
            approval: "none",
        };
        db.replace_secret_assignments("a", &[passable], "human", 1, summary, &covered)
            .unwrap()
            .unwrap();
        // a passes it to b (passable), b passes it to c.
        assert!(matches!(
            db.share_secrets("b", "a", &[passable], 2, &covered).unwrap(),
            Shared::Done(_, revoked) if revoked.is_empty()
        ));
        assert!(matches!(
            db.share_secrets("c", "b", &[grant("1", "tool")], 3, &covered)
                .unwrap(),
            Shared::Done(..)
        ));
        // Another giver cannot replace it, and a missing secret changes nothing.
        assert!(matches!(
            db.share_secrets("c", "a", &[grant("1", "tool")], 4, &covered).unwrap(),
            Shared::Taken(name) if name == "TOKEN"
        ));
        assert!(matches!(
            db.share_secrets("c", "b", &[grant("missing", "tool")], 4, &covered)
                .unwrap(),
            Shared::Missing
        ));
        assert_eq!(db.secret_assignments("c").unwrap()[0].origin, "b");

        // The user makes it restricted on a: b's copy and c's go in the same commit.
        let (_, revoked) = db
            .replace_secret_assignments("a", &[grant("1", "tool")], "human", 6, summary, &covered)
            .unwrap()
            .unwrap();
        let mut ids: Vec<&str> = revoked.iter().map(|(id, _)| id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["b", "c"]);
        assert_eq!(revoked.iter().find(|(id, _)| id == "c").unwrap().1.len(), 1);
        assert!(db.secret_assignments("b").unwrap().is_empty());
        assert!(db.secret_assignments("c").unwrap().is_empty());
        assert_eq!(
            audits(&db)
                .iter()
                .filter(|(a, _)| a == "secrets.revoke")
                .count(),
            2
        );

        // b withdrawing what it shared with nobody revokes nothing; withdrawing what a
        // shared with b also revokes what b passed on.
        db.replace_secret_assignments("a", &[passable], "human", 7, summary, &covered)
            .unwrap()
            .unwrap();
        db.share_secrets("b", "a", &[passable], 8, &covered)
            .unwrap();
        db.share_secrets("c", "b", &[grant("1", "tool")], 8, &covered)
            .unwrap();
        let Shared::Done((_, after), revoked) =
            db.share_secrets("b", "a", &[], 9, &covered).unwrap()
        else {
            panic!("withdrawn");
        };
        assert!(after.is_empty());
        assert_eq!(revoked.len(), 1, "c's copy from b goes with it");
        let outcomes = |action: &str, target: &str| -> Vec<String> {
            db.connection
                .prepare(
                    "SELECT outcome FROM agent_audit WHERE action=?1 AND target=?2 ORDER BY id",
                )
                .unwrap()
                .query_map([action, target], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            outcomes("secrets.revoke", "b").last().map(String::as_str),
            Some("TOKEN"),
            "a withdrawal names what was withdrawn"
        );
        assert!(
            outcomes("secrets.delegate", "b")
                .iter()
                .all(|o| !o.is_empty()),
            "no blank delegation records"
        );
        assert!(
            !outcomes("secrets.delegate", "b")
                .join(",")
                .contains("nnvalue"),
            "never values"
        );
        assert!(db.secret_assignments("c").unwrap().is_empty());

        // A user edit that changes the terms of a delegated grant makes it the user's own.
        db.share_secrets("b", "a", &[grant("1", "tool")], 10, &covered)
            .unwrap();
        let ((_, kept), _) = db
            .replace_secret_assignments("b", &[grant("1", "tool")], "human", 11, summary, &covered)
            .unwrap()
            .unwrap();
        assert_eq!(kept[0].origin, "a", "same terms keep the origin");
        let ((_, taken), _) = db
            .replace_secret_assignments("b", &[passable], "human", 12, summary, &covered)
            .unwrap()
            .unwrap();
        assert_eq!(taken[0].origin, "human", "changed terms become the user's");

        // Deleting a giver revokes its copies in the same commit as the deletion.
        db.connection
            .execute_batch("INSERT INTO sessions VALUES ('d','{}','{}');")
            .unwrap();
        db.share_secrets("d", "b", &[grant("1", "tool")], 13, &covered)
            .unwrap();
        let revoked = db.delete_revoking("b", &covered, 14).unwrap();
        assert_eq!(revoked.len(), 1);
        assert!(db.secret_assignments("d").unwrap().is_empty());
    }

    /// A reader on another connection, like a secret use, must never see a copy whose
    /// giver no longer covers it: the change and its revocations commit together.
    #[test]
    fn readers_never_see_a_copy_its_giver_no_longer_covers() {
        let path = std::env::temp_dir().join(format!(
            "agentworks-delegation-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        let mut db = Store::open(&path).unwrap();
        db.connection
            .execute_batch("INSERT INTO sessions VALUES ('a','{}','{}'),('b','{}','{}');")
            .unwrap();
        db.create_secret("1", "TOKEN", "", &value(b"nnvalue"), 1)
            .unwrap()
            .unwrap();
        let summary = |_: &[SecretAssignment]| Vec::new();
        let covered = |giver: Option<&SecretAssignment>, _: &SecretAssignment| {
            giver.is_some_and(|g| g.delegation == "passable")
        };
        let passable = SecretGrant {
            secret_id: "1",
            delivery: "tool",
            delegation: "passable",
            approval: "none",
        };
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (path, done) = (path.clone(), done.clone());
            std::thread::spawn(move || {
                let connection = Connection::open(&path).unwrap();
                connection
                    .busy_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                let (mut reads, mut copies) = (0, 0);
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    // One statement, as authorize() reads: b's copy and a's own row.
                    let (copy, giver): (Option<String>, Option<String>) = connection
                        .query_row(
                            "SELECT (SELECT origin FROM session_secrets WHERE session_id='b' AND secret_id='1'),
                                    (SELECT delegation FROM session_secrets WHERE session_id='a' AND secret_id='1')",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap();
                    if copy.is_some() {
                        copies += 1;
                        assert_eq!(
                            giver.as_deref(),
                            Some("passable"),
                            "b held a copy a no longer covered"
                        );
                    }
                    reads += 1;
                }
                (reads, copies)
            })
        };
        for round in 0..200 {
            db.replace_secret_assignments("a", &[passable], "human", round, summary, &covered)
                .unwrap()
                .unwrap();
            db.share_secrets("b", "a", &[grant("1", "tool")], round, &covered)
                .unwrap();
            db.replace_secret_assignments(
                "a",
                &[grant("1", "tool")],
                "human",
                round,
                summary,
                &covered,
            )
            .unwrap()
            .unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let (reads, copies) = reader.join().unwrap();
        assert!(
            reads > 0 && copies > 0,
            "the reader saw both states ({reads}, {copies})"
        );
        for suffix in ["", "-wal", "-shm", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
