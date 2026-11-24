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
        let mut rejected_override = None;
        if let Some(override_id) = explicit_account_override {
            match accounts
                .iter()
                .find(|a| a.id == override_id && a.drive_enabled)
            {
                Some(acct) => {
                    return RouteDecision {
                        profile: acct.profile,
                        target_account_id: Some(acct.id),
                        reason: format!("user 1-click override -> {}", acct.label),
                        overridden_by_user: true,
                    };
                }
                // Stale/disabled override: route automatically but say so in the reason.
                None => rejected_override = Some(override_id),
            }
        }
        let mut decision = self.resolve_auto(accounts, calendar_event);
        if let Some(id) = rejected_override {
            decision.reason = format!(
                "override {id} ignored (not a connected Drive account); {}",
                decision.reason
            );
        }
        decision
    }

    fn resolve_auto(
        &self,
        accounts: &[ConnectedAccount],
        calendar_event: Option<&CalendarEvent>,
    ) -> RouteDecision {
        if let Some(ev) = calendar_event {
            let has_work_domain = ev
                .organizer_email
                .iter()
                .chain(ev.attendees.iter().map(|a| &a.email))
                .any(|email| {
                    email
                        .rsplit_once('@')
                        .map(|(_, dom)| {
                            let dom = dom.trim().to_ascii_lowercase();
                            self.work_domains.contains(&dom)
                        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::account;
    use chrono::Utc;
    use vx_core::{Attendee, CloudAccountKind};

    fn event(profile: AccountProfile, attendee: &str) -> CalendarEvent {
        CalendarEvent {
            external_id: "e1".into(),
            account_id: Uuid::new_v4(),
            profile,
            title: "Sync".into(),
            start_time: Utc::now(),
            end_time: Utc::now(),
            organizer_email: Some("me@gmail.com".into()),
            organizer_name: None,
            attendees: vec![Attendee {
                email: attendee.into(),
                display_name: None,
                response_status: None,
            }],
            meeting_url: None,
            description: None,
        }
    }

    fn setup() -> (AccountRouter, Vec<ConnectedAccount>) {
        let pme = account(CloudAccountKind::GoogleWorkspace, AccountProfile::WorkPme);
        let personal = account(CloudAccountKind::GooglePersonal, AccountProfile::Personal);
        let router = AccountRouter::new(
            vec![" PrimeMarketingExperts.com ".into()],
            AccountProfile::Personal,
        );
        (router, vec![pme, personal])
    }

    #[test]
    fn pme_attendee_routes_to_pme_drive() {
        let (r, accts) = setup();
        let d = r.resolve(
            &accts,
            Some(&event(
                AccountProfile::Personal,
                "Bob@PrimeMarketingExperts.com",
            )),
            None,
        );
        assert_eq!(d.profile, AccountProfile::WorkPme);
        assert_eq!(d.target_account_id, Some(accts[0].id));
        assert!(!d.overridden_by_user);
    }

    #[test]
    fn non_pme_meeting_routes_to_personal_drive() {
        let (r, accts) = setup();
        let d = r.resolve(
            &accts,
            Some(&event(AccountProfile::Personal, "friend@gmail.com")),
            None,
        );
        assert_eq!(d.target_account_id, Some(accts[1].id));
        // No calendar context at all -> configured default (Personal).
        let d = r.resolve(&accts, None, None);
        assert_eq!(d.target_account_id, Some(accts[1].id));
    }

    #[test]
    fn pme_calendar_event_routes_to_pme_even_without_pme_attendees() {
        let (r, accts) = setup();
        let d = r.resolve(
            &accts,
            Some(&event(AccountProfile::WorkPme, "client@acme.com")),
            None,
        );
        assert_eq!(d.target_account_id, Some(accts[0].id));
    }

    #[test]
    fn one_click_override_wins() {
        let (r, accts) = setup();
        let ev = event(AccountProfile::WorkPme, "bob@primemarketingexperts.com");
        let d = r.resolve(&accts, Some(&ev), Some(accts[1].id));
        assert_eq!(d.target_account_id, Some(accts[1].id));
        assert!(d.overridden_by_user);
    }

    #[test]
    fn invalid_override_is_reported_and_auto_routed() {
        let (r, mut accts) = setup();
        let ev = event(AccountProfile::Personal, "bob@primemarketingexperts.com");
        let unknown = Uuid::new_v4();
        let d = r.resolve(&accts, Some(&ev), Some(unknown));
        assert!(!d.overridden_by_user);
        assert_eq!(d.target_account_id, Some(accts[0].id));
        assert!(d.reason.contains("ignored"));

        accts[1].drive_enabled = false;
        let personal_id = accts[1].id;
        let d = r.resolve(&accts, Some(&ev), Some(personal_id));
        assert!(!d.overridden_by_user);
        assert_ne!(d.target_account_id, Some(personal_id));
    }
}
