use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vx_core::{AccountProfile, CalendarEvent, ConnectedAccount};

/// Deterministic target-account routing decision (Work PME vs Personal + 1-click UI override).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteDecision {
    pub profile: AccountProfile,
    pub target_account_id: Option<Uuid>,
    pub reason: String,
    pub overridden_by_user: bool,
}

/// Routes a meeting to the right Google Drive destination based on user override,
/// matched calendar account/attendee domains, or configured default profile.
pub struct AccountRouter {
    work_domains: Vec<String>,
    default_profile: AccountProfile,
}

impl AccountRouter {
    pub fn new(work_domains: Vec<String>, default_profile: AccountProfile) -> Self {
        Self {
            work_domains: work_domains
                .into_iter()
                .map(|d| d.trim().to_ascii_lowercase())
                .filter(|d| !d.is_empty())
                .collect(),
            default_profile,
        }
    }

    pub fn resolve(
        &self,
        accounts: &[ConnectedAccount],
        calendar_event: Option<&CalendarEvent>,
        explicit_account_override: Option<Uuid>,
    ) -> RouteDecision {
        if let Some(override_id) = explicit_account_override
            && let Some(acct) = accounts.iter().find(|a| a.id == override_id)
        {
            return RouteDecision {
                profile: acct.profile,
                target_account_id: Some(acct.id),
                reason: format!("user 1-click override -> {}", acct.label),
                overridden_by_user: true,
            };
        }

        if let Some(ev) = calendar_event {
            let has_work_domain = ev
                .organizer_email
                .iter()
                .chain(ev.attendees.iter().map(|a| &a.email))
                .any(|email| {
                    email
                        .rsplit_once('@')
                        .map(|(_, dom)| self.work_domains.iter().any(|w| w == &dom.to_ascii_lowercase()))
                        .unwrap_or(false)
                });

            let target_profile = if has_work_domain {
                AccountProfile::WorkPme
            } else {
                ev.profile
            };

            if let Some(acct) = accounts
                .iter()
                .find(|a| a.drive_enabled && a.profile == target_profile)
            {
                return RouteDecision {
                    profile: target_profile,
                    target_account_id: Some(acct.id),
                    reason: format!("calendar match ({}) -> {}", ev.title, acct.label),
                    overridden_by_user: false,
                };
            }
        }

        let fallback = accounts
            .iter()
            .find(|a| a.drive_enabled && a.profile == self.default_profile)
            .or_else(|| accounts.iter().find(|a| a.drive_enabled));

        RouteDecision {
            profile: fallback.map(|a| a.profile).unwrap_or(self.default_profile),
            target_account_id: fallback.map(|a| a.id),
            reason: "default profile fallback".to_string(),
            overridden_by_user: false,
        }
    }
}
