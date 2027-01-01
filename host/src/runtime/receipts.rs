//! Receipts are derived from the kernel commit, the collector and the loader.
//! Neither error messages nor the current scope revision prove publication.
use super::{
    Host, ImageVersion,
    timeouts::CallCleanupError,
    updates::{PublishedLoadError, RestartRequired, StalePlan},
};
use dylib_loader::Mapping;
use plugin_sdk::{ComponentError, Result, host::ReconcileError};
use serde::Serialize;
use serde_json::{Value, json};
use std::fmt;

pub use super::rules::UpdateStage;

/// Collection observed after a successful business call. This may include
/// work retired by a peer. It does not describe the health of all images.
#[derive(Debug)]
pub struct CallReceipt {
    /// `NotApplicable` when the host skipped collection, `Completed` when
    /// collection succeeded, or `Pending`, `Failed` or `Unknown` on error.
    pub retirement: UpdateStage,
    /// First failed retirement observed in the host's scope, if known.
    /// Compare with `last_reclamation_failure.revision` in [`Host::explain`].
    /// This is not the revision of the business call.
    pub failed_revision: Option<u64>,
    /// First observed cleanup error, including a possible retirement timeout.
    /// Do not replay the completed business call because of this error.
    pub cleanup_error: Option<ComponentError>,
}

/// A primary failure or a later cleanup problem. Messages are for people.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateIssue {
    pub stage: &'static str,
    pub message: String,
}

/// A completed operator transaction. The selected version can be suspended.
/// `revision` is exact when provided. `observed_revision` is a later sample.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateReceipt {
    pub operation: &'static str,
    pub id: String,
    pub published: bool,
    pub publication: UpdateStage,
    pub retirement: UpdateStage,
    pub release: UpdateStage,
    pub current: Option<ImageVersion>,
    pub registered: bool,
    pub revision: Option<u64>,
    pub observed_revision: u64,
    pub stage: Option<&'static str>,
    pub errors: Vec<UpdateIssue>,
    pub unregister_error: Option<String>,
    pub restart_required: bool,
    pub quarantined: Vec<&'static str>,
    /// Prior generations of this slot still present in the loader registry.
    pub remaining_images: Vec<u64>,
}

/// The operation failed without publishing a new selection. Additional errors
/// (including failed rollback) are retained in the same format as published errors.
#[derive(Debug)]
pub struct RejectedUpdate {
    pub details: Value,
    cause: ComponentError,
}

impl fmt::Display for RejectedUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(f)
    }
}
impl std::error::Error for RejectedUpdate {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

#[derive(Default)]
pub(super) struct Failures {
    cause: Option<ComponentError>,
    issues: Vec<UpdateIssue>,
    retirement: Option<UpdateStage>,
    failed_revision: Option<u64>,
}

impl Failures {
    fn note(&mut self, stage: &'static str, message: String) {
        let issue = UpdateIssue { stage, message };
        if !self.issues.contains(&issue) {
            self.issues.push(issue);
        }
    }

    pub(super) fn record(&mut self, stage: &'static str, error: ComponentError) {
        self.note(stage, error.to_string());
        self.cause.get_or_insert(error);
    }

    pub(super) fn retirement(&mut self, status: UpdateStage, error: ComponentError) {
        // A timeout cannot erase a cleanup failure we have already seen.
        if self.retirement != Some(UpdateStage::Failed) {
            self.retirement = Some(status);
        }
        self.record("retirement", error);
    }

    pub(super) fn reclamation(&mut self, revision: Option<u64>, issue: &impl fmt::Debug) {
        self.failed_revision = self.failed_revision.or(revision);
        self.retirement(
            UpdateStage::Failed,
            format!("retirement failed, inspect status: {issue:?}").into(),
        );
    }

    fn reconcile(&mut self, error: ComponentError) {
        // Display for Reclamation only contains a count. Preserve its nested
        // cause and each failed scope, even if a later collect also fails.
        if let Some(reconcile) = error.downcast_ref::<ReconcileError>() {
            self.explain(reconcile);
        } else {
            self.note("activation", error.to_string());
        }
        self.cause = Some(error);
    }

    fn explain(&mut self, error: &ReconcileError) {
        if let ReconcileError::Reclamation { issues, cause, .. } = error {
            if let Some(cause) = cause {
                self.explain(cause);
            }
            self.retirement = Some(UpdateStage::Failed);
            for failure in issues {
                self.note(
                    "retirement",
                    format!("retirement failed, inspect status: {failure:?}"),
                );
            }
        } else {
            let cause = match error {
                ReconcileError::Descendant { cause, .. } => {
                    self.note("descendant", error.to_string());
                    cause.as_ref()
                }
                _ => {
                    self.note("activation", error.to_string());
                    error
                }
            };
            if let ReconcileError::Prepare(
                plugin_sdk::host::PrepareError::Component { cleanup, .. }
                | plugin_sdk::host::PrepareError::Interrupted { cleanup, .. },
            ) = cause
            {
                for failure in cleanup {
                    self.note(
                        "candidate_cleanup",
                        format!("{}: {}", failure.component, failure.reason),
                    );
                }
            }
        }
    }

    fn quarantine(&mut self, live: &[Mapping]) -> Vec<&'static str> {
        let mut names = Vec::new();
        for image in live {
            if let Some(reason) = &image.quarantine {
                names.push(image.name);
                self.note(
                    "release",
                    format!("{} #{}: {reason}", image.name, image.serial),
                );
            }
        }
        names.sort_unstable();
        names.dedup();
        if !names.is_empty() && self.cause.is_none() {
            self.cause = Some(
                RestartRequired {
                    reason: "image quarantined".into(),
                    details: json!({"restart_required":true, "quarantined": names}),
                }
                .into(),
            );
        }
        names
    }

    // Only a lifecycle operation checks all images. Historical quarantine
    // stays visible through diagnostics and must not become a call failure.
    pub(super) fn finish_call<T>(
        self,
        request: Result<T>,
        collected: bool,
    ) -> Result<(T, CallReceipt)> {
        let (value, cleanup_error) = match super::rules::after_cleanup(request, self.cause) {
            Ok(pair) => pair,
            Err((call, None)) => return Err(call),
            Err((call, Some(cleanup))) => return Err(CallCleanupError { call, cleanup }.into()),
        };
        let retirement = self.retirement.unwrap_or(if collected {
            UpdateStage::Completed
        } else {
            UpdateStage::NotApplicable
        });
        Ok((
            value,
            CallReceipt {
                retirement,
                failed_revision: self.failed_revision,
                cleanup_error,
            },
        ))
    }

    pub(super) fn check(mut self, host: &Host) -> Result<()> {
        self.quarantine(&host.loader.report().live);
        self.cause.map_or(Ok(()), Err)
    }
}

/// A target report proves the commit's exact revision. Service edits, child
/// failures and failed reclamations can prove publication without a revision.
pub(super) struct Publication {
    stage: UpdateStage,
    revision: Option<u64>,
    pub(super) failures: Failures,
}

impl Publication {
    pub(super) fn applied(revision: Option<u64>, changed: bool) -> Self {
        Self {
            stage: if changed {
                UpdateStage::Completed
            } else {
                UpdateStage::NotApplicable
            },
            revision,
            failures: Failures::default(),
        }
    }

    pub(super) fn error(error: ComponentError) -> Self {
        let published = matches!(
            error.downcast_ref::<ReconcileError>(),
            Some(
                ReconcileError::Descendant { .. }
                    | ReconcileError::Reclamation {
                        published: true,
                        ..
                    }
            )
        );
        let mut result = Self::applied(None, published);
        if !published {
            result.stage = UpdateStage::Failed;
        }
        result.failures.reconcile(error);
        result
    }

    pub(super) fn rejected(stage: &'static str, error: ComponentError) -> Self {
        let mut result = Self::applied(None, false);
        result.stage = UpdateStage::Failed;
        result.failures.record(stage, error);
        result
    }

    pub(super) fn published(&self) -> bool {
        self.stage == UpdateStage::Completed
    }

    pub(super) fn finish(
        mut self,
        host: &Host,
        operation: &'static str,
        id: &str,
        previous: &[u64],
    ) -> Result<UpdateReceipt> {
        let live = host.loader.report().live;
        let published = self.published();
        let (release, remaining_images) = release_status(published, previous, &live);
        let quarantined = self.failures.quarantine(&live);
        if release == UpdateStage::Pending {
            self.failures
                .record("release", "previous plugin image still loaded".into());
        }
        let Failures {
            cause,
            issues,
            retirement,
            ..
        } = self.failures;
        let receipt = UpdateReceipt {
            operation,
            id: id.to_owned(),
            published,
            publication: self.stage,
            retirement: retirement.unwrap_or(if published && !previous.is_empty() {
                UpdateStage::Completed
            } else {
                UpdateStage::NotApplicable
            }),
            release,
            current: host.active.get(id).map(|s| s.version.clone()),
            registered: host.registered.contains_key(id),
            revision: self.revision,
            observed_revision: host.observed_revision(),
            stage: issues.first().map(|issue| issue.stage),
            unregister_error: issues
                .iter()
                .find(|i| i.stage == "unregister")
                .map(|i| i.message.clone()),
            errors: issues,
            restart_required: !quarantined.is_empty(),
            quarantined,
            remaining_images,
        };
        let Some(cause) = cause else {
            return Ok(receipt);
        };
        let details = json!(receipt);
        if published {
            Err(PublishedLoadError { details, cause }.into())
        } else if cause.is::<RestartRequired>() {
            Err(RestartRequired {
                details,
                reason: "image quarantined".into(),
            }
            .into())
        } else {
            Err(RejectedUpdate { details, cause }.into())
        }
    }
}

// A name can be reused before the old image is unmapped. Only loader serials
// identify prior mappings. Other slots and pre-existing quarantines must not
// provide either positive or negative evidence of this operation's release.
fn release_status(published: bool, previous: &[u64], live: &[Mapping]) -> (UpdateStage, Vec<u64>) {
    let mut remaining = Vec::new();
    let mut failed = false;
    for image in live
        .iter()
        .filter(|m| published && previous.contains(&m.serial))
    {
        remaining.push(image.serial);
        failed |= image.quarantine.is_some();
    }
    let state = super::rules::release_stage(
        published,
        !previous.is_empty(),
        !remaining.is_empty(),
        failed,
    );
    (state, remaining)
}

impl Host {
    /// The scope revision at the time of this read, not proof that an earlier
    /// request committed. Pair with `inspect` when recovering a lost receipt.
    pub fn observed_revision(&self) -> u64 {
        self.kernel.status(self.scope()).revision
    }

    // A validation error need not identify an approved slot. Never guess a
    // plugin ID from a build name, reread the profile or echo a plan token.
    pub(super) fn validation_error(&self, cause: ComponentError) -> ComponentError {
        if cause.is::<StalePlan>() || cause.is::<RestartRequired>() {
            // Keep existing downcasts and the exact policy payload.
            return cause;
        }
        let mut failures = Failures::default();
        failures.note("validation", cause.to_string());
        let quarantined = failures.quarantine(&self.loader.report().live);
        RejectedUpdate {
            cause,
            details: json!({
                "operation":"load","id":null,"current":null,"registered":null,
                "published":false,"publication":UpdateStage::Failed,
                "retirement":UpdateStage::NotApplicable,"release":UpdateStage::NotApplicable,
                "revision":null,"observed_revision":self.observed_revision(),
                "stage":"validation","errors":failures.issues,
                "restart_required":!quarantined.is_empty(),"quarantined":quarantined,
                "remaining_images":[],"unregister_error":null
            }),
        }
        .into()
    }

    pub(super) fn previous_images(&self, id: &str) -> Vec<u64> {
        self.loader
            .report()
            .live
            .into_iter()
            .filter(|m| m.name == id && m.quarantine.is_none())
            .map(|m| m.serial)
            .collect()
    }
}

#[cfg(test)]
mod tests;
