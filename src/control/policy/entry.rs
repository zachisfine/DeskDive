//! Focused-entry evidence is independent of editability and target preflight.
use super::{PolicyDecision, PolicyReason, PolicyRequest, PolicyState, UnknownTextFocus};
use crate::{
    control::SurfaceBindingRef,
    desktop::{EntryReason, EntrySource, EntryState, WindowIdentity, index::INDEX_CAPACITY},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryPlatform {
    MacOs,
    Windows,
    Linux,
}

impl Default for EntryPlatform {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

struct ProtectedTarget {
    binding: SurfaceBindingRef,
    window: Option<WindowIdentity>,
    sampled_mono_us: u64,
}

#[derive(Default)]
pub(super) struct ProtectedEntries {
    targets: Vec<ProtectedTarget>,
    overflow: bool,
}

impl PolicyState {
    pub(super) fn check_entry(
        &mut self,
        request: &PolicyRequest,
        strict: bool,
    ) -> Result<PolicyDecision, PolicyReason> {
        use PolicyDecision::{Pass, RequireReview};
        use PolicyReason::{EntryEvidenceRequired, ProtectedEntry};
        let entry = request.entry.as_ref();
        let sample = entry.map(|e| e.sample);
        let positive = sample.filter(|s| s.state == EntryState::Protected);
        let requires_entry = request.action.requires_entry_check();
        if !requires_entry && positive.is_none() {
            return Ok(Pass);
        }

        // Focus may have moved since the observation. Only a missing probe
        // identity on a subsequent check needs the pinned foreground.
        let evidence = &request.target.evidence;
        let window = match entry {
            Some(e) if positive.is_some() || e.window.is_some() => &e.window,
            _ => &evidence.foreground,
        };
        let targets = &mut self.protected.targets;
        let prior = targets
            .iter()
            .position(|t| t.binding == evidence.binding && &t.window == window);
        if let Some(sample) = positive {
            if let Some(i) = prior {
                targets[i].sampled_mono_us = targets[i].sampled_mono_us.max(sample.sampled_mono_us);
            } else if targets.len() < INDEX_CAPACITY {
                targets.push(ProtectedTarget {
                    binding: evidence.binding,
                    window: window.clone(),
                    sampled_mono_us: sample.sampled_mono_us,
                });
            } else {
                // Never evict a positive and then accept a timeout for it.
                self.protected.overflow = true;
            }
            return if requires_entry {
                Err(ProtectedEntry)
            } else {
                Ok(Pass)
            };
        }

        let source = match self.platform {
            EntryPlatform::MacOs => EntrySource::Ax,
            EntryPlatform::Windows => EntrySource::Uia,
            EntryPlatform::Linux => EntrySource::AtSpi,
        };
        let matching = entry.filter(|e| {
            e.sample.source == source
                && e.window == evidence.foreground
                && e.window.as_ref().is_some_and(|w| !w.id.trim().is_empty())
        });
        if let Some(clear) =
            matching.filter(|e| e.sample.state == EntryState::Clear && e.sample.reason.is_none())
        {
            if let Some(i) = prior {
                if clear.sample.sampled_mono_us <= targets[i].sampled_mono_us {
                    return Err(ProtectedEntry);
                }
                targets.swap_remove(i);
            }
            return Ok(Pass);
        }
        if prior.is_some() {
            return Err(ProtectedEntry);
        }
        if strict || self.protected.overflow {
            return Err(EntryEvidenceRequired);
        }
        if self.platform == EntryPlatform::MacOs {
            // Only AX can report genuine dual-source NoValue, with a stable
            // application and window for the trusted local confirmation card.
            if self.unknown_text_focus == UnknownTextFocus::Confirm
                && matching.is_some_and(|e| {
                    e.sample.state == EntryState::UnknownFocus
                        && e.sample.reason == Some(EntryReason::NoValue)
                })
                && request.app().is_some()
            {
                return Ok(RequireReview {
                    source: super::ReviewSource::EntryEvidence,
                    reason: super::ReviewReason::UnknownFocus,
                });
            }
        } else if sample.is_none_or(|s| s.state == EntryState::Unavailable) {
            return Ok(Pass);
        }
        Err(EntryEvidenceRequired)
    }
}
