//! The bot's settings (`config.json`): checking them, reading and writing the file, and the per-profile rules
//! that decide which posts go out. Used by the bot and by the settings page, so both accept exactly the same
//! things.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use nostr::key::PublicKey;
use nostr::nips::nip19::ToBech32 as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The settings, in the one shape the file is saved in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// Nothing is checked or sent, except on "Check now".
    pub paused: bool,
    /// Minutes between two checks of the archive; 0: only on "Check now".
    pub every_minutes: u32,
    /// Relays the notes are sent to, and where recipients' private-message relay lists are looked up.
    pub relays: Vec<String>,
    /// The profiles to mirror.
    pub accounts: Vec<Account>,
}

/// One profile to mirror: who gets its posts, and which posts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    /// The name in the profile's page address on public-feeds.org, or an X numeric ID.
    pub name: String,
    /// Publish its posts as public notes.
    pub notes: bool,
    /// People (npub addresses) who get each post as a private message.
    pub dm_to: Vec<String>,
    pub reposts: bool,
    /// Answers to somebody else's post.
    pub replies: bool,
    /// Lowercase words or phrases; a post needs one of them. Empty: every post.
    pub only: Vec<String>,
    /// Lowercase words or phrases; a post with one of them is left out.
    pub skip: Vec<String>,
    /// How many of the newest posts to send the first time the profile is seen.
    pub backfill: u32,
}

/// What kind of post a rule is asked about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PostTraits {
    pub is_repost: bool,
    /// It answers somebody else's post, or one missing from the archive.
    pub is_reply: bool,
}

impl Account {
    /// Whether this profile's rules let a post out. `text`: the post as it would be published (a repost's or
    /// quoted post's words count too).
    pub fn passes_rules(&self, traits: PostTraits, text: &str) -> bool {
        if (traits.is_repost && !self.reposts) || (traits.is_reply && !self.replies) {
            return false;
        }
        let lower = text.to_lowercase();
        if !self.only.is_empty() && !self.only.iter().any(|word| lower.contains(word.as_str())) {
            return false;
        }
        !self.skip.iter().any(|word| lower.contains(word.as_str()))
    }
}

/// What the settings page shows before any `config.json` exists.
pub fn starter_config() -> Config {
    Config {
        paused: false,
        every_minutes: 60,
        relays: ["wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net"].map(String::from).to_vec(),
        accounts: Vec::new(),
    }
}

/// What a newly added profile starts with.
pub fn starter_account() -> Account {
    Account {
        name: String::new(),
        notes: true,
        dm_to: Vec::new(),
        reposts: true,
        replies: true,
        only: Vec::new(),
        skip: Vec::new(),
        backfill: 10,
    }
}

/// A list given as an array or as text with one item per line or comma: trimmed, no blanks, no repeats.
fn list(value: Option<&Value>) -> Vec<String> {
    let items: Vec<String> = match value {
        Some(Value::Array(items)) => items.iter().filter_map(text_of).collect(),
        Some(Value::String(text)) => text.split(['\n', ',']).map(String::from).collect(),
        _ => Vec::new(),
    };
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for item in items.iter().map(|item| item.trim()).filter(|item| !item.is_empty()) {
        if !out.iter().any(|kept| kept == item) {
            out.push(item.to_owned());
        }
    }
    out
}

/// A text or a number, as text.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A given value, where JSON `null` counts as not given.
fn given<'a>(object: &'a Value, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|value| !value.is_null())
}

fn flag(value: Option<&Value>, fallback: bool) -> bool {
    match value {
        None => fallback,
        Some(Value::Bool(on)) => *on,
        Some(Value::String(text)) => text == "true",
        Some(_) => false,
    }
}

fn whole_number(value: Option<&Value>, fallback: u32, what: &str, min: u32, max: u32) -> Result<u32> {
    let number = match value {
        None => Some(fallback),
        Some(Value::String(text)) if text.trim().is_empty() => Some(fallback),
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(Value::Number(number)) => number.as_u64().and_then(|n| u32::try_from(n).ok()),
        Some(_) => None,
    };
    match number {
        Some(number) if (min..=max).contains(&number) => Ok(number),
        _ => bail!("{what} must be a whole number from {min} to {max}"),
    }
}

/// A recipient as an npub address. A secret key pasted by mistake is refused without being repeated.
fn npub(text: &str, place: &str) -> Result<String> {
    let address = text.strip_prefix("nostr:").unwrap_or(text);
    if address.get(.."nsec1".len()).is_some_and(|start| start.eq_ignore_ascii_case("nsec1")) {
        bail!(
            "{place}: one recipient is a secret key (nsec), not an address. Remove it, and treat that key as leaked if this page is not yours alone"
        );
    }
    let is_hex = address.len() == 64 && address.bytes().all(|byte| byte.is_ascii_hexdigit());
    let parsed =
        if is_hex || address.starts_with("npub1") { PublicKey::parse(&address.to_lowercase()).ok() } else { None };
    match parsed.and_then(|key| key.to_bech32().ok()) {
        Some(address) => Ok(address),
        None => {
            let shown: String = text.chars().take(24).collect();
            bail!("{place}: \"{shown}\" is not an npub address")
        }
    }
}

/// The public key behind an npub address.
///
/// # Errors
/// When `address` is not one; addresses that went through [`normalize_config`] always are.
pub fn pubkey_of(address: &str) -> Result<PublicKey> {
    PublicKey::parse(address).with_context(|| format!("\"{address}\" is not an npub address"))
}

/// Decodes `%XX` sequences of a page address; left as written when they do not give valid text.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|pair| std::str::from_utf8(pair).ok());
        match (bytes[i], hex.and_then(|pair| u8::from_str_radix(pair, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// One profile to mirror. `entry`: its settings, or just its name. `inherited`: values given once for all
/// profiles (the first version of the file had `notes`, `dmTo` and `backfill` at the top).
fn normalize_account(entry: &Value, inherited: &Value) -> Result<Account> {
    let mut name = match entry {
        Value::Object(_) => given(entry, "name").and_then(text_of).unwrap_or_default(),
        other => text_of(other).unwrap_or_default(),
    }
    .trim()
    .to_owned();
    if name.is_empty() {
        bail!("a profile has no name");
    }
    // A page address (…/a/Qualcomm/x.html) gives its name; spaces are written _ there.
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let in_address = name.split_once("/a/").map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default());
        match in_address.filter(|segment| !segment.is_empty()) {
            Some(segment) => name = percent_decode(segment),
            None => {
                let shown: String = name.chars().take(60).collect();
                bail!("\"{shown}\" is not the address of a public-feeds.org profile page");
            }
        }
    }
    let name = name.split_whitespace().collect::<Vec<_>>().join("_");
    let place = format!("profile \"{name}\"");

    let dm_to = list(given(entry, "dmTo").or_else(|| given(inherited, "dmTo")));
    let mut recipients: Vec<String> = Vec::with_capacity(dm_to.len());
    for text in &dm_to {
        let address = npub(text, &place)?;
        if !recipients.contains(&address) {
            recipients.push(address);
        }
    }
    let lowercase = |key| list(given(entry, key)).iter().map(|word| word.to_lowercase()).collect();
    let account = Account {
        notes: flag(given(entry, "notes"), flag(given(inherited, "notes"), true)),
        dm_to: recipients,
        reposts: flag(given(entry, "reposts"), true),
        replies: flag(given(entry, "replies"), true),
        only: lowercase("only"),
        skip: lowercase("skip"),
        backfill: whole_number(
            given(entry, "backfill").or_else(|| given(inherited, "backfill")),
            10,
            &format!("{place}: the number of posts sent the first time"),
            0,
            100_000,
        )?,
        name,
    };
    if !account.notes && account.dm_to.is_empty() {
        bail!("{place}: turn on public notes or add a recipient, otherwise nothing is sent");
    }
    Ok(account)
}

/// Checks settings and returns them in the one shape the file is saved in.
///
/// # Errors
/// When the settings cannot work; the message can be shown to the person editing.
pub fn normalize_config(raw: &Value) -> Result<Config> {
    if !raw.is_object() {
        bail!("the settings must be a JSON object");
    }
    let relays = list(given(raw, "relays"));
    if relays.is_empty() {
        bail!("add at least one relay");
    }
    for url in &relays {
        let host = url.strip_prefix("wss://").or_else(|| url.strip_prefix("ws://")).unwrap_or_default();
        if host.is_empty() || host.starts_with('/') || url.contains(char::is_whitespace) {
            let shown: String = url.chars().take(60).collect();
            bail!("relay \"{shown}\" must be an address starting with wss://");
        }
    }
    let every_minutes = whole_number(given(raw, "everyMinutes"), 60, "the minutes between two checks", 0, 10080)?;
    if (1..5).contains(&every_minutes) {
        bail!("check at most every 5 minutes (or 0: only on \"Check now\"); the archive changes about once a day");
    }
    let entries = match given(raw, "accounts") {
        None => &[][..],
        Some(Value::Array(entries)) => entries.as_slice(),
        Some(_) => bail!("\"accounts\" must be a list"),
    };
    let mut accounts: Vec<Account> = Vec::with_capacity(entries.len());
    for entry in entries {
        let account = normalize_account(entry, raw)?;
        if accounts.iter().any(|known| known.name.to_lowercase() == account.name.to_lowercase()) {
            bail!("profile \"{}\" is listed twice", account.name);
        }
        accounts.push(account);
    }
    Ok(Config { paused: flag(given(raw, "paused"), false), every_minutes, relays, accounts })
}

/// The settings in `path`, checked; none when there is no file yet.
///
/// # Errors
/// When the file cannot be read, is not JSON, or holds settings that cannot work.
pub fn read_config(path: &Path) -> Result<Option<Config>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => bail!("cannot be read ({error})"),
    };
    let raw: Value = match serde_json::from_str(&text) {
        Ok(raw) => raw,
        Err(error) => bail!("not valid JSON ({error})"),
    };
    normalize_config(&raw).map(Some)
}

/// Checks settings, saves them to `path` in one step, and returns what was saved.
///
/// # Errors
/// When the settings cannot work (the file is then left alone) or the file cannot be written.
pub fn write_config(path: &Path, raw: &Value) -> Result<Config> {
    let config = normalize_config(raw)?;
    let text = serde_json::to_string_pretty(&config).context("the settings could not be written out")?;
    write_private(path, format!("{text}\n").as_bytes())
        .with_context(|| format!("{} cannot be written", path.display()))?;
    Ok(config)
}

/// Writes a file only its owner can read, replacing any earlier one in a single step.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_dir;

    // The example key pair of the NIP-19 specification.
    const HEX: &str = "3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d";
    const NPUB: &str = "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6";

    /// Working settings, with `extra` keys set or replaced.
    fn base(extra: Value) -> Value {
        let mut raw = json!({ "relays": ["wss://relay.example.com"], "accounts": ["Example"] });
        for (key, value) in extra.as_object().into_iter().flatten() {
            raw[key] = value.clone();
        }
        raw
    }

    /// The profile "Example" with `extra` settings, as normalized.
    fn account(extra: Value) -> Result<Account> {
        let mut entry = json!({ "name": "Example" });
        for (key, value) in extra.as_object().into_iter().flatten() {
            entry[key] = value.clone();
        }
        Ok(normalize_config(&base(json!({ "accounts": [entry] })))?.accounts.remove(0))
    }

    fn refusal(result: Result<impl std::fmt::Debug>) -> String {
        result.expect_err("should be refused").to_string()
    }

    #[test]
    fn a_bare_name_gets_every_default() {
        let config = normalize_config(&base(json!({}))).expect("valid");
        assert_eq!(
            serde_json::to_value(&config).expect("serializable"),
            json!({
                "paused": false, "everyMinutes": 60, "relays": ["wss://relay.example.com"],
                "accounts": [{ "name": "Example", "notes": true, "dmTo": [], "reposts": true, "replies": true, "only": [], "skip": [], "backfill": 10 }],
            })
        );
    }

    #[test]
    fn the_starter_settings_and_starter_profile_are_valid() {
        let starter = starter_config();
        assert_eq!(normalize_config(&serde_json::to_value(&starter).expect("serializable")).expect("valid"), starter);
        let mut profile = serde_json::to_value(starter_account()).expect("serializable");
        profile["name"] = json!("Example");
        assert_eq!(account(profile).expect("valid"), Account { name: "Example".into(), ..starter_account() });
    }

    #[test]
    fn what_was_saved_reads_back_the_same() {
        let saved = normalize_config(&base(json!({
            "paused": true, "everyMinutes": 0,
            "accounts": [{ "name": "Example", "notes": false, "dmTo": [NPUB], "reposts": false, "only": ["a"], "skip": ["b"], "backfill": 0 }],
        })))
        .expect("valid");
        assert_eq!(normalize_config(&serde_json::to_value(&saved).expect("serializable")).expect("valid"), saved);
    }

    #[test]
    fn the_first_file_format_still_works() {
        // `notes`, `dmTo` and `backfill` given once for all profiles.
        let config = normalize_config(&json!({
            "relays": ["wss://relay.example.com"], "accounts": ["One", "Two"], "notes": false, "dmTo": [NPUB], "backfill": 3,
        }))
        .expect("valid");
        for (account, name) in config.accounts.iter().zip(["One", "Two"]) {
            assert_eq!(
                (account.name.as_str(), account.notes, account.dm_to.as_slice(), account.backfill),
                (name, false, &[NPUB.to_owned()][..], 3)
            );
        }
    }

    #[test]
    fn lists_may_come_as_text_as_the_page_sends_them() {
        let config = normalize_config(&json!({
            "relays": " wss://a.example.com \n\nwss://b.example.com\nwss://a.example.com",
            "everyMinutes": "30",
            "accounts": [{ "name": "Example", "dmTo": format!("{NPUB}\n {HEX} "), "only": "Budget, climate change", "skip": " Giveaway ", "backfill": "" }],
        }))
        .expect("valid");
        assert_eq!(config.relays, ["wss://a.example.com", "wss://b.example.com"]);
        assert_eq!(config.every_minutes, 30);
        let expected = Account {
            name: "Example".into(),
            dm_to: vec![NPUB.into()],
            only: vec!["budget".into(), "climate change".into()],
            skip: vec!["giveaway".into()],
            ..starter_account()
        };
        assert_eq!(config.accounts, [expected]);
    }

    #[test]
    fn a_profile_can_be_named_by_its_page_address_with_spaces_or_by_x_id() {
        let name = |given: Value| account(json!({ "name": given })).map(|account| account.name);
        assert_eq!(
            name(json!("https://public-feeds.org/a/Qatar_Foundation/x.html")).expect("valid"),
            "Qatar_Foundation"
        );
        assert_eq!(name(json!("https://public-feeds.org/a/Beyonc%C3%A9/x.html")).expect("valid"), "Beyoncé");
        assert_eq!(name(json!(" Qatar Foundation ")).expect("valid"), "Qatar_Foundation");
        assert_eq!(name(json!(84_623_395)).expect("valid"), "84623395");
        assert!(
            refusal(name(json!("https://example.com/somewhere")))
                .contains("not the address of a public-feeds.org profile page")
        );
    }

    #[test]
    fn recipients_are_npub_or_hex_and_anything_else_is_refused() {
        assert_eq!(account(json!({ "dmTo": [format!("nostr:{NPUB}")] })).expect("valid").dm_to, [NPUB]);
        assert_eq!(pubkey_of(NPUB).expect("valid").to_hex(), HEX);
        assert_eq!(
            refusal(account(json!({ "dmTo": ["alice@example.com"] }))),
            "profile \"Example\": \"alice@example.com\" is not an npub address"
        );
        assert!(refusal(account(json!({ "dmTo": ["npub1notreal"] }))).contains("is not an npub address"));
    }

    #[test]
    fn a_secret_key_pasted_as_a_recipient_is_refused_and_not_repeated() {
        // The example secret key of the NIP-19 specification.
        let nsec = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";
        let message = refusal(account(json!({ "dmTo": [nsec] })));
        assert!(message.contains("secret key"));
        assert!(!message.contains(&nsec[..12]));
    }

    #[test]
    fn settings_that_cannot_work_are_refused_with_a_plain_reason() {
        let config = |extra: Value| refusal(normalize_config(&base(extra)));
        assert!(refusal(normalize_config(&Value::Null)).contains("JSON object"));
        assert!(config(json!({ "relays": [] })).contains("at least one relay"));
        assert!(
            config(json!({ "relays": ["https://relay.example.com"] }))
                .contains("must be an address starting with wss://")
        );
        assert!(config(json!({ "relays": ["wss://"] })).contains("must be an address starting with wss://"));
        assert!(config(json!({ "everyMinutes": 2 })).contains("at most every 5 minutes"));
        assert!(config(json!({ "everyMinutes": "often" })).contains("whole number"));
        assert!(config(json!({ "everyMinutes": 1.5 })).contains("whole number"));
        assert!(config(json!({ "accounts": "Example" })).contains("must be a list"));
        assert!(config(json!({ "accounts": [""] })).contains("has no name"));
        assert!(config(json!({ "accounts": ["Example", "example"] })).contains("listed twice"));
        assert!(refusal(account(json!({ "backfill": -1 }))).contains("whole number from 0"));
        assert!(refusal(account(json!({ "notes": false }))).contains("turn on public notes or add a recipient"));
    }

    #[test]
    fn no_profile_at_all_is_allowed() {
        // The bot then waits.
        assert!(normalize_config(&json!({ "relays": ["ws://127.0.0.1:10547"] })).expect("valid").accounts.is_empty());
    }

    #[test]
    fn reading_and_writing_the_file() {
        let dir = test_dir("config");
        let path = dir.join("config.json");
        assert_eq!(read_config(&path).expect("no file is fine"), None);

        let saved =
            write_config(&path, &base(json!({ "accounts": [{ "name": "Example", "only": "News" }] }))).expect("saved");
        assert_eq!(read_config(&path).expect("readable"), Some(saved.clone()));
        let mode = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).expect("exists").permissions());
        assert_eq!(mode & 0o777, 0o600);

        assert!(refusal(write_config(&path, &base(json!({ "relays": [] })))).contains("at least one relay"));
        assert_eq!(read_config(&path).expect("readable"), Some(saved), "a refused save leaves the file alone");

        fs::write(&path, "{ \"relays\": [").expect("writable");
        assert!(refusal(read_config(&path)).contains("not valid JSON"));
    }

    #[test]
    fn rules_cover_reposts_replies_words_to_require_and_words_to_refuse() {
        let plain = PostTraits::default();
        let repost = PostTraits { is_repost: true, is_reply: false };
        let reply = PostTraits { is_repost: false, is_reply: true };
        let rules = |extra: Value| account(extra).expect("valid");
        assert!(rules(json!({})).passes_rules(plain, "anything"));
        assert!(!rules(json!({ "reposts": false })).passes_rules(repost, "x"));
        assert!(rules(json!({ "reposts": false })).passes_rules(plain, "x"));
        assert!(!rules(json!({ "replies": false })).passes_rules(reply, "x"));
        assert!(rules(json!({ "only": "budget, climate change" })).passes_rules(plain, "On Climate Change today"));
        assert!(!rules(json!({ "only": "budget, climate change" })).passes_rules(plain, "On the weather today"));
        assert!(!rules(json!({ "skip": "giveaway" })).passes_rules(plain, "Big GIVEAWAY now"));
        assert!(!rules(json!({ "only": "budget", "skip": "giveaway" })).passes_rules(plain, "budget giveaway"));
    }
}
