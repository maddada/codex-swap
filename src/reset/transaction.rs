//! Serialize and journal one-credit redemptions across the TUI and watcher.
//! Persist the attempt before the network request, then keep its key through
//! ambiguous failures. A stale quota reading cannot authorize a second credit.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) struct OwnerLock(File);

impl Drop for OwnerLock {
    fn drop(&mut self) {
        // Unix flock follows the open file description. A concurrent fork may
        // retain a copy until exec, past the end of our transaction.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

pub(super) fn lock(dir: &Path, key: &str) -> Result<OwnerLock> {
    fsutil::lock(&dir.join(format!("{key}.lock")), true, false)
        .map(OwnerLock)
        .context("reset operation is busy or could not acquire its lock")
}

#[cfg(all(unix, test))]
#[test]
fn ending_an_owner_transaction_releases_the_lock_even_with_an_inherited_descriptor() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let held = lock(dir.path(), "owner")?;
    let _inherited = held.0.try_clone()?;
    assert!(lock(dir.path(), "owner").is_err());
    drop(held);
    let _next = lock(dir.path(), "owner")?;
    Ok(())
}

#[derive(Clone, Deserialize, Serialize)]
struct WindowStamp {
    duration_minutes: Option<i64>,
    resets_at: Option<i64>,
    remaining_percent: f64,
    // For an original response without a deadline, allow a full period to
    // elapse before considering evidence that the server replaced the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacement_after: Option<i64>,
}

impl WindowStamp {
    fn recovered(&self, snapshot: &Snapshot, now: i64, can_replace: bool) -> bool {
        let mut same_period = snapshot
            .windows
            .iter()
            .filter(|w| w.duration_minutes == self.duration_minutes);
        if same_period.clone().next().is_none() && can_replace {
            let Some(old_end) = self
                .resets_at
                .or(self.replacement_after)
                .filter(|&at| at <= now)
            else {
                return false;
            };
            let current = snapshot.covered_durations();
            let no_longer_covered =
                !current.is_empty() && self.duration_minutes.is_some_and(|d| !current.contains(&d));
            return snapshot.windows.iter().any(|w| {
                let (Some(end), Some(minutes)) = (w.resets_at, w.duration_minutes) else {
                    return false;
                };
                let start = end.saturating_sub(minutes.saturating_mul(60));
                start <= now
                    && now < end
                    && ((no_longer_covered && current.contains(&minutes)) || start >= old_end)
            });
        }
        same_period.any(|w| {
            if w.remaining_percent > self.remaining_percent.max(1.0) {
                return true;
            }
            // Revisions to a still-running window's ETA are not evidence
            // of a refill. Let a missed polling interval span a real rollover
            // only if the original period ended and the new period started.
            match (self.resets_at, w.resets_at, self.duration_minutes) {
                (Some(prior_end), Some(new_end), Some(minutes)) if minutes > 0 => {
                    let new_start = new_end.saturating_sub(minutes.saturating_mul(60));
                    now >= prior_end
                        && new_end > now
                        && new_start <= now
                        && new_start >= prior_end.saturating_sub(120)
                }
                _ => false,
            }
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Attempt {
    credit_id: String,
    request: String,
    expires_at: Option<i64>,
    depleted: Vec<WindowStamp>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Record {
    pending: Option<Attempt>,
    // Last confirmed or retired credit. A disappearing/expired credit leaves
    // an ambiguous outcome until its quota observations have caught up.
    last_credit: Option<String>,
    #[serde(default)]
    unconfirmed: bool,
    depleted: Vec<WindowStamp>,
}

pub(crate) fn journal_unresolved(bytes: &[u8]) -> Result<bool> {
    let record: Record =
        serde_json::from_slice(bytes).context("invalid reset transaction journal")?;
    Ok(record.pending.is_some() || record.unconfirmed)
}

impl Record {
    fn observe(&mut self, snapshot: &Snapshot, now: i64) -> bool {
        // A response can be lost after a POST. Complete inventory or known
        // expiration proves that the old request cannot use this credit again,
        // but neither proves a successful redemption. Keep its quota fence.
        let gone = self.pending.as_ref().is_some_and(|p| {
            p.expires_at.is_some_and(|t| t <= now) || snapshot.inventory_excludes(&p.credit_id)
        });
        if gone {
            let p = self.pending.take().expect("checked pending");
            self.depleted = p.depleted;
            self.last_credit = Some(p.credit_id);
            self.unconfirmed = true;
        }
        let old_len = self.depleted.len();
        // A partial quota response or truncated credit inventory cannot prove
        // that an old allowance disappeared. A replacement also needs either
        // a plan that excludes the old window, or a later measured period.
        let can_replace = snapshot.complete_window_list
            && snapshot.detail_error.is_none()
            && self
                .last_credit
                .as_deref()
                .is_some_and(|id| snapshot.inventory_excludes(id));
        let mut migrated = false;
        for prior in &mut self.depleted {
            if prior.resets_at.is_none() && prior.replacement_after.is_none() {
                // Older journals may lack both a timestamp and a reset ETA.
                prior.replacement_after = Some(
                    now.saturating_add(prior.duration_minutes.unwrap_or(0).saturating_mul(60)),
                );
                migrated = true;
            }
        }
        if self.depleted.iter().any(|w| w.remaining_percent <= 1.0) {
            // An unrelated high weekly balance needn't rise after a nearly
            // empty 5h window recovered. Track the original depleted windows.
            // This also handles old journals which stored every nonfull window.
            self.depleted.retain(|prior| {
                prior.remaining_percent <= 1.0 && !prior.recovered(snapshot, now, can_replace)
            });
        } else if self
            .depleted
            .iter()
            .any(|prior| prior.recovered(snapshot, now, can_replace))
        {
            // A manual redemption may happen well above the automatic limits.
            // Any covered balance actually recovering confirms a refreshed read.
            self.depleted.clear();
        }
        // An expiry can retire an uncertain request before either endpoint
        // catches up. Even when there were no measured windows to stamp, keep
        // the record until a complete inventory and quota observation agree.
        let settled = self.unconfirmed && self.depleted.is_empty() && can_replace;
        if settled {
            self.unconfirmed = false;
        }
        gone || migrated || settled || self.depleted.len() != old_len
    }

    fn waiting(&self, snapshot: &Snapshot, now: i64) -> bool {
        self.unconfirmed
            || !self.depleted.is_empty()
            || self.last_credit.as_ref().is_some_and(|id| {
                snapshot
                    .credits
                    .iter()
                    .flatten()
                    .any(|c| c.id == *id && eligible_credit(c, now))
            })
    }

    fn hold_reason(&self, id: &str, snapshot: &Snapshot, now: i64) -> Option<&'static str> {
        if self.last_credit.as_deref() == Some(id) {
            return Some(
                "Credit already used or no longer available. Waiting for updated inventory.",
            );
        }
        if self.pending.is_none() && self.waiting(snapshot, now) {
            return Some(if self.unconfirmed {
                "Previous redemption unconfirmed. Waiting for the quota window to update."
            } else {
                "Previous credit used. Waiting for the quota window to update."
            });
        }
        None
    }

    fn decision(&self, snapshot: &Snapshot, policy: &Policy, now: i64) -> Decision {
        let pending = self.pending.as_ref().map(|p| p.credit_id.as_str());
        let decision = decision_for(snapshot, policy, now, pending);
        if let Some(reason) = decision
            .credit_id
            .as_ref()
            .and_then(|id| self.hold_reason(id, snapshot, now))
        {
            Decision::hold(reason)
        } else {
            decision
        }
    }
}

pub(super) struct Journal {
    path: PathBuf,
    record: Record,
}

impl Journal {
    pub fn load(dir: &Path, key: &str) -> Result<Self> {
        let path = dir.join(format!("{key}.json"));
        let record = match fsutil::optional_bytes(&path)? {
            Some(bytes) => {
                serde_json::from_slice(&bytes).context("invalid reset transaction journal")?
            }
            None => Record::default(),
        };
        Ok(Self { path, record })
    }

    fn save(&self) -> Result<()> {
        fsutil::atomic_json(&self.path, &self.record)
    }

    pub fn pending_id(&self) -> Option<&str> {
        self.record.pending.as_ref().map(|p| p.credit_id.as_str())
    }

    pub fn reconcile(&mut self, snapshot: &Snapshot, now: i64) -> Result<()> {
        if self.record.observe(snapshot, now) {
            self.save()?;
        }
        Ok(())
    }

    pub fn preview(&self, snapshot: &Snapshot, policy: &Policy, now: i64) -> Decision {
        let mut view = self.record.clone();
        view.observe(snapshot, now);
        view.decision(snapshot, policy, now)
    }

    #[cfg(test)]
    pub fn awaiting_refresh(&self, snapshot: &Snapshot, now: i64) -> bool {
        let mut view = self.record.clone();
        view.observe(snapshot, now);
        view.waiting(snapshot, now)
    }

    fn finish(&mut self, consumed: bool) -> Result<()> {
        let pending = self
            .record
            .pending
            .take()
            .context("no pending reset operation")?;
        if consumed {
            self.record.unconfirmed = false;
            self.record.last_credit = Some(pending.credit_id);
            self.record.depleted = pending.depleted;
        }
        self.save()
    }

    pub fn attempt(
        &mut self,
        credit_id: &str,
        snapshot: &Snapshot,
        now: i64,
        auto_threshold: Option<u8>,
        consume: impl FnOnce(&str, &str, &mut dyn FnMut() -> Result<()>) -> Result<Option<Outcome>>,
    ) -> Result<String> {
        self.reconcile(snapshot, now)?;
        if let Some(reason) = self.record.hold_reason(credit_id, snapshot, now) {
            return Ok(reason.into());
        }
        let mut prepared = None;
        if let Some(pending) = &self.record.pending {
            ensure!(
                pending.credit_id == credit_id,
                "a previous credit redemption is unconfirmed; select its original credit to retry"
            );
        } else {
            let credit = snapshot
                .credits
                .iter()
                .flatten()
                .find(|c| c.id == credit_id && eligible_credit(c, now))
                .context("selected credit is no longer available")?;
            let expires_at = match credit.expiry {
                Expiry::At(t) => Some(t),
                _ => None,
            };
            let has_covered = snapshot.windows.iter().any(|w| is_covered(snapshot, w));
            let depleted = snapshot
                .windows
                .iter()
                .filter(|w| {
                    if let Some(limit) = auto_threshold {
                        is_covered(snapshot, w)
                            && w.remaining_percent <= f64::from(limit)
                            && w.resets_at
                                .is_some_and(|at| at.saturating_sub(now) > NEAR_RECOVERY_SECONDS)
                    } else {
                        w.remaining_percent < 100.0 && (is_covered(snapshot, w) || !has_covered)
                    }
                })
                .map(|w| WindowStamp {
                    duration_minutes: w.duration_minutes,
                    resets_at: w.resets_at,
                    remaining_percent: w.remaining_percent,
                    replacement_after: w.resets_at.is_none().then(|| {
                        now.saturating_add(w.duration_minutes.unwrap_or(0).saturating_mul(60))
                    }),
                })
                .collect();
            // The backend recommends a UUID. Generate a name-based UUIDv8 for
            // this logical attempt, and persist it before any potentially
            // irreversible side effect.
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_nanos()
                .to_string();
            let digest =
                Sha256::digest(serde_json::to_vec(&(credit_id, std::process::id(), stamp))?);
            let mut bytes: [u8; 16] = digest[..16].try_into().expect("128-bit UUID");
            bytes[6] = (bytes[6] & 0x0f) | 0x80;
            bytes[8] = (bytes[8] & 0x3f) | 0x80;
            let h = format!("{:032x}", u128::from_be_bytes(bytes));
            let request = format!(
                "{}-{}-{}-{}-{}",
                &h[..8],
                &h[8..12],
                &h[12..16],
                &h[16..20],
                &h[20..]
            );
            prepared = Some(Attempt {
                credit_id: credit_id.into(),
                request,
                expires_at,
                depleted,
            });
        }
        let pending = self
            .record
            .pending
            .as_ref()
            .or(prepared.as_ref())
            .context("no prepared reset")?;
        let request = pending.request.clone();
        // Persist only after the transport has completed all preflight checks.
        // From this point a crash or network failure must reuse the same key.
        let result = consume(credit_id, &request, &mut || {
            if let Some(attempt) = prepared.take() {
                self.record.pending = Some(attempt);
                self.save()?;
            }
            Ok(())
        });
        let outcome = result.with_context(|| {
            if self.record.pending.is_some() {
                "redemption not confirmed; its request ID is saved for a safe retry"
            } else {
                "redemption preflight failed; no redemption request was sent"
            }
        })?;
        let Some(outcome) = outcome else {
            return Ok(
                "No request sent. Account, eligibility or quota changed; refresh to review.".into(),
            );
        };
        self.finish(matches!(outcome, Outcome::Reset | Outcome::AlreadyRedeemed))?;
        let id = credit_id.escape_debug();
        Ok(match outcome {
            Outcome::Reset => {
                format!("One credit used (ID {id}). Refreshing quota may take a moment.")
            }
            Outcome::AlreadyRedeemed => {
                format!("Previous redemption confirmed by the server (credit {id}).")
            }
            Outcome::NothingToReset => {
                "Server reports no allowance currently qualifies for a reset.".into()
            }
            Outcome::NoCredit => "Server reports no banked reset credit is available.".into(),
        })
    }
}
