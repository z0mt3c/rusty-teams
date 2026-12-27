use std::collections::{BTreeMap, BTreeSet};

use rand::RngCore;
use store::Store;

use crate::policy::{Access, AgentPolicy, DEFAULT_PORT};

/// The home org's permissions and the global switches.
const SETTINGS_KEY: &str = "mcp.settings";
/// Guest orgs' permissions: a `[tenant id]` line, then the same lines as `SETTINGS_KEY`.
const ORG_SETTINGS_KEY: &str = "mcp.org_settings";
/// Before 0.6.2 the policy shared this key with the agent settings, so each save erased the other.
const LEGACY_SETTINGS_KEY: &str = "agents.settings";
const TOKEN_KEY: &str = "agents.token";
const TOKEN_BYTES: usize = 32;
const ALL_KEYWORD: &str = "all";
const SELECTED_PREFIX: &str = "selected:";

pub fn load(store: &Store) -> AgentPolicy {
    let mut policy = load_home(store);
    if let Some(text) = store.meta(ORG_SETTINGS_KEY).ok().flatten() {
        policy.orgs = parse_orgs(&text);
    }
    policy
}

fn load_home(store: &Store) -> AgentPolicy {
    if let Some(text) = store.meta(SETTINGS_KEY).ok().flatten() {
        return parse(&text);
    }
    let legacy = store
        .meta(LEGACY_SETTINGS_KEY)
        .ok()
        .flatten()
        .filter(|text| !text.trim_start().starts_with('{'));
    let Some(text) = legacy else {
        return AgentPolicy::default();
    };
    let policy = parse(&text);
    save(store, &policy);
    policy
}

/// Where the running app listens, for the `teams` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalServer {
    pub port: u16,
    pub token: String,
}

/// Reads the app's data without writing to it. None when local access is off.
pub fn local_server(database: &std::path::Path) -> store::Result<Option<LocalServer>> {
    let read = |key| store::read_meta(database, key);
    let (Some(settings), Some(token)) = (read(SETTINGS_KEY)?, read(TOKEN_KEY)?) else {
        return Ok(None);
    };
    let policy = parse(&settings);
    Ok(
        (policy.enabled && !token.is_empty()).then_some(LocalServer {
            port: policy.port,
            token,
        }),
    )
}

pub fn save(store: &Store, policy: &AgentPolicy) {
    let _ = store.set_meta(SETTINGS_KEY, &serialize(policy));
    let _ = store.set_meta(ORG_SETTINGS_KEY, &serialize_orgs(&policy.orgs));
}

pub fn load_or_create_token(store: &Store) -> store::Result<String> {
    match store.meta(TOKEN_KEY)? {
        Some(token) if !token.is_empty() => Ok(token),
        _ => regenerate_token(store),
    }
}

pub(crate) fn random_token() -> String {
    let mut bytes = [0_u8; TOKEN_BYTES];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn regenerate_token(store: &Store) -> store::Result<String> {
    let token = random_token();
    store.set_meta(TOKEN_KEY, &token)?;
    Ok(token)
}

fn serialize_access(access: &Access) -> String {
    match access {
        Access::None => String::new(),
        Access::All => ALL_KEYWORD.to_owned(),
        Access::Selected(ids) => format!(
            "{SELECTED_PREFIX}{}",
            ids.iter().cloned().collect::<Vec<_>>().join(",")
        ),
    }
}

fn parse_access(value: &str) -> Access {
    if value == ALL_KEYWORD {
        return Access::All;
    }
    let Some(list) = value.strip_prefix(SELECTED_PREFIX) else {
        return Access::None;
    };
    let ids: BTreeSet<String> = list
        .split(',')
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect();
    Access::Selected(ids)
}

fn serialize(policy: &AgentPolicy) -> String {
    [
        ("enabled", policy.enabled.to_string()),
        ("port", policy.port.to_string()),
        ("chats", serialize_access(&policy.chats)),
        ("channels", serialize_access(&policy.channels)),
        ("write", policy.write.to_string()),
        ("review", policy.review.to_string()),
        ("calendar", policy.calendar.to_string()),
        ("calendar_details", policy.calendar_details.to_string()),
        ("transcripts", policy.transcripts.to_string()),
        ("meetings", policy.meetings.to_string()),
        ("organize", policy.organize.to_string()),
        ("manage", policy.manage.to_string()),
        ("status", policy.status.to_string()),
        ("calls", policy.calls.to_string()),
        ("runs", policy.runs.to_string()),
        ("settings", policy.settings.to_string()),
        (
            "allowed_host",
            policy.allowed_host.clone().unwrap_or_default(),
        ),
    ]
    .iter()
    .map(|(key, value)| format!("{key}={value}"))
    .collect::<Vec<_>>()
    .join("\n")
}

fn serialize_orgs(orgs: &BTreeMap<String, AgentPolicy>) -> String {
    orgs.iter()
        .map(|(tenant_id, policy)| format!("[{tenant_id}]\n{}", serialize(policy)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_orgs(text: &str) -> BTreeMap<String, AgentPolicy> {
    let mut orgs = BTreeMap::new();
    let mut current: Option<(String, String)> = None;
    for line in text.lines() {
        if let Some(tenant_id) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            if let Some((tenant_id, lines)) = current.take() {
                orgs.insert(tenant_id, parse(&lines));
            }
            current = Some((tenant_id.to_owned(), String::new()));
        } else if let Some((_, lines)) = &mut current {
            lines.push_str(line);
            lines.push('\n');
        }
    }
    if let Some((tenant_id, lines)) = current {
        orgs.insert(tenant_id, parse(&lines));
    }
    orgs
}

fn parse(text: &str) -> AgentPolicy {
    let mut policy = AgentPolicy::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let flag = value == "true";
        match key {
            "enabled" => policy.enabled = flag,
            "port" => policy.port = value.parse().unwrap_or(DEFAULT_PORT),
            "chats" => policy.chats = parse_access(value),
            "channels" => policy.channels = parse_access(value),
            "write" | "propose" => policy.write = flag,
            "review" => policy.review = flag,
            "calendar" => policy.calendar = flag,
            "calendar_details" => policy.calendar_details = flag,
            "transcripts" => policy.transcripts = flag,
            "meetings" => policy.meetings = flag,
            "organize" => policy.organize = flag,
            "manage" => policy.manage = flag,
            "status" => policy.status = flag,
            "calls" => policy.calls = flag,
            "runs" => policy.runs = flag,
            "settings" => policy.settings = flag,
            "allowed_host" => policy.allowed_host = crate::policy::normalize_allowed_host(value),
            _ => {}
        }
    }
    if !policy.calendar {
        policy.calendar_details = false;
    }
    policy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_field() {
        let policy = AgentPolicy {
            enabled: true,
            port: 50123,
            chats: Access::Selected(
                ["19:abc@thread.v2", "19:def@unq.gbl.spaces"]
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect(),
            ),
            channels: Access::All,
            write: true,
            review: false,
            calendar: true,
            calendar_details: true,
            transcripts: true,
            meetings: true,
            organize: true,
            manage: true,
            status: true,
            calls: true,
            runs: true,
            settings: true,
            allowed_host: Some("teams.example.com".to_owned()),
            granted: BTreeSet::new(),
            orgs: BTreeMap::new(),
        };
        assert_eq!(parse(&serialize(&policy)), policy);
    }

    #[test]
    fn calendar_details_cannot_stay_on_without_calendar_access() {
        let policy = parse("calendar=false\ncalendar_details=true");
        assert!(!policy.calendar);
        assert!(!policy.calendar_details);
    }

    #[test]
    fn existing_settings_stay_the_home_orgs_and_guests_start_closed() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_meta(SETTINGS_KEY, "enabled=true\nchats=all\nwrite=true")
            .unwrap();
        let policy = load(&store);
        assert!(policy.enabled && policy.write);
        assert_eq!(policy.chats, Access::All);
        assert!(policy.orgs.is_empty());
        assert!(!policy.for_org(Some("tenant-b")).can_read_any_kind("c1"));
        assert!(policy.for_org(None).can_read_any_kind("c1"));
    }

    #[test]
    fn guest_orgs_save_and_load_beside_the_home_org() {
        let store = Store::open_in_memory().unwrap();
        let mut policy = AgentPolicy {
            enabled: true,
            chats: Access::All,
            ..AgentPolicy::default()
        };
        policy.orgs.insert(
            "tenant-b".to_owned(),
            AgentPolicy {
                enabled: true,
                chats: Access::Selected(BTreeSet::from(["19:b@thread.v2".to_owned()])),
                write: true,
                review: false,
                ..AgentPolicy::default()
            },
        );
        policy
            .orgs
            .insert("tenant-c".to_owned(), AgentPolicy::default());
        save(&store, &policy);
        assert_eq!(load(&store), policy);
        assert_eq!(
            parse(&store.meta(SETTINGS_KEY).unwrap().unwrap()),
            AgentPolicy {
                orgs: BTreeMap::new(),
                ..policy.clone()
            }
        );
    }

    #[test]
    fn empty_selection_round_trips() {
        let policy = AgentPolicy {
            chats: Access::Selected(BTreeSet::new()),
            ..AgentPolicy::default()
        };
        assert_eq!(parse(&serialize(&policy)), policy);
    }

    #[test]
    fn older_settings_keep_writing_and_review_it() {
        let policy = parse("enabled=true\npropose=true");
        assert!(policy.write && policy.review);
    }

    #[test]
    fn garbage_falls_back_to_default() {
        assert_eq!(parse("\u{0}\u{1}nonsense\n==\n"), AgentPolicy::default());
        let policy = parse("port=banana\nchats=everything\nenabled=maybe");
        assert_eq!(policy, AgentPolicy::default());
    }

    #[test]
    fn saves_and_loads_through_the_store() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(load(&store), AgentPolicy::default());
        let policy = AgentPolicy {
            enabled: true,
            write: true,
            ..AgentPolicy::default()
        };
        save(&store, &policy);
        assert_eq!(load(&store), policy);
    }

    #[test]
    fn the_policy_moves_off_the_key_it_shared_with_the_agent_settings() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_meta(LEGACY_SETTINGS_KEY, "enabled=true\nchats=all")
            .unwrap();
        assert!(load(&store).enabled);
        store
            .set_meta(LEGACY_SETTINGS_KEY, "{\"agents\":[]}")
            .unwrap();
        let policy = load(&store);
        assert!(policy.enabled);
        assert_eq!(policy.chats, Access::All);
    }

    #[test]
    fn agent_settings_on_the_old_key_are_not_read_as_a_policy() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_meta(LEGACY_SETTINGS_KEY, "{\"agents\":[]}")
            .unwrap();
        assert_eq!(load(&store), AgentPolicy::default());
        assert_eq!(store.meta(SETTINGS_KEY).unwrap(), None);
    }

    #[test]
    fn a_server_without_a_token_is_not_found() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db.sqlite");
        let store = Store::open(&path).unwrap();
        let policy = AgentPolicy {
            enabled: true,
            ..AgentPolicy::default()
        };
        save(&store, &policy);
        store.set_meta(TOKEN_KEY, "").unwrap();
        assert!(local_server(&path).unwrap().is_none());
        let token = load_or_create_token(&store).unwrap();
        assert_eq!(local_server(&path).unwrap().unwrap().token, token);
    }

    #[test]
    fn token_is_created_once_and_regenerated_on_demand() {
        let store = Store::open_in_memory().unwrap();
        let first = load_or_create_token(&store).unwrap();
        assert_eq!(first.len(), TOKEN_BYTES * 2);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        assert_eq!(load_or_create_token(&store).unwrap(), first);
        let second = regenerate_token(&store).unwrap();
        assert_ne!(second, first);
        assert_eq!(load_or_create_token(&store).unwrap(), second);
    }
}
