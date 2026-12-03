//! The bot: one pass over the profiles in the settings, and the loop that runs passes when they are due.
//!
//! Each mirrored X account gets its own Nostr identity, derived from the one secret in `secret.key`. Its posts
//! go out as public notes, as private messages to the people listed for it, or both.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use hmac::{Hmac, KeyInit as _, Mac as _};
use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
// `::time`: the Nostr prelude has a module of the same name.
use ::time::OffsetDateTime;
use ::time::format_description::well_known::Rfc3339;

use crate::archive::{Archive, ArchiveAccount, Node, NodeKind, Person, SITE, install_tls_provider};
use crate::config::{Account, Config, PostTraits, pubkey_of, read_config, write_private};
use crate::render::{Rendered, html_to_text, own_posts, published_ms, render_post, who, x_id};

/// Between two events, to stay under relay rate limits.
const PAUSE: Duration = Duration::from_millis(500);
/// How long relays get to connect, and to answer a question.
const RELAY_WAIT: Duration = Duration::from_secs(5);
/// How many lines of the last pass the settings page can show.
const LOG_LINES: usize = 500;

/// Where the bot keeps its three files.
#[derive(Debug, Clone)]
pub struct Paths {
    pub config: PathBuf,
    pub secret: PathBuf,
    pub state: PathBuf,
}

impl Paths {
    pub fn in_dir(dir: &Path) -> Self {
        Self { config: dir.join("config.json"), secret: dir.join("secret.key"), state: dir.join("state.json") }
    }
}

/// What the last pass printed: shown on the terminal as it happens, and kept for the settings page.
#[derive(Debug, Default)]
pub struct Log(Mutex<VecDeque<String>>);

impl Log {
    pub fn line(&self, text: impl Into<String>) {
        let text = text.into();
        println!("{text}");
        let mut lines = lock(&self.0);
        if lines.len() == LOG_LINES {
            lines.pop_front();
        }
        lines.push_back(text);
    }

    fn clear(&self) {
        lock(&self.0).clear();
    }

    fn lines(&self) -> Vec<String> {
        lock(&self.0).iter().cloned().collect()
    }
}

/// A lock that outlives a panic elsewhere: what it guards here is always left in a usable state.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the bot is doing, as the settings page names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Phase {
    #[serde(rename = "starting")]
    Starting,
    #[serde(rename = "no settings")]
    NoSettings,
    /// `config.json` exists but cannot be used; `Status::problem` says why.
    #[serde(rename = "broken settings")]
    BrokenSettings,
    #[serde(rename = "paused")]
    Paused,
    #[serde(rename = "waiting")]
    Waiting,
    #[serde(rename = "running")]
    Running,
}

/// When the last pass ended and whether every profile went through.
#[derive(Debug, Clone, Serialize)]
pub struct LastPass {
    pub at: String,
    pub ok: bool,
}

/// What the settings page shows about the bot.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub phase: Phase,
    /// Why the bot is not working, when the settings are missing or wrong.
    pub problem: Option<String>,
    pub last_pass: Option<LastPass>,
    pub next_pass: Option<String>,
}

/// One mirror of a profile, for the settings page.
#[derive(Debug, Serialize)]
struct MirrorInfo {
    label: Option<String>,
    npub: Option<String>,
    sent: usize,
}

/// The status, the last pass's output and each profile's mirrors.
#[derive(Debug, Serialize)]
pub struct Report {
    #[serde(flatten)]
    status: Status,
    log: Vec<String>,
    mirrors: BTreeMap<String, Vec<MirrorInfo>>,
}

/// What the bot remembers about one mirrored account (`state.json`). A post maps to its note ID once sent, to
/// "" once left out by a rule: either way it is settled, so a rule changed later only applies to later posts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    posts: BTreeMap<String, String>,
    /// The profile name in the settings this account was mirrored for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    npub: Option<String>,
    /// Fingerprint of the Nostr profile last published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    /// Posts published after this moment go out; older ones never do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<String>,
    /// The archive's version stamp of the posts file last gone through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    accounts: BTreeMap<String, Saved>,
}

/// `state.json`, in memory and on disk.
#[derive(Debug)]
struct Store {
    path: PathBuf,
    /// A dry run saves nothing.
    read_only: bool,
    state: State,
}

impl Store {
    fn load(path: &Path, read_only: bool) -> Result<Self> {
        let state = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).with_context(|| format!("{} is damaged", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(error) => return Err(error).with_context(|| format!("{} cannot be read", path.display())),
        };
        Ok(Self { path: path.to_owned(), read_only, state })
    }

    fn get(&self, account_id: &str) -> Saved {
        self.state.accounts.get(account_id).cloned().unwrap_or_default()
    }

    /// Records where an account stands and writes the file.
    fn put(&mut self, account_id: &str, saved: &Saved) -> Result<()> {
        self.state.accounts.insert(account_id.to_owned(), saved.clone());
        if self.read_only {
            return Ok(());
        }
        let text = serde_json::to_string_pretty(&self.state).context("the state could not be written out")?;
        write_private(&self.path, format!("{text}\n").as_bytes())
            .with_context(|| format!("{} cannot be written", self.path.display()))
    }
}

/// The notes a reply continues, when it answers another post of the same mirror.
#[derive(Debug, Clone)]
struct Thread {
    root: String,
    parent: String,
}

/// Everything shared between the bot's loop and the settings page.
#[derive(Debug)]
pub struct App {
    pub paths: Paths,
    /// Print what would be published; send and save nothing.
    pub dry_run: bool,
    pub log: Log,
    status: Mutex<Status>,
    run_requested: AtomicBool,
}

impl App {
    pub fn new(dir: &Path, dry_run: bool) -> Self {
        Self {
            paths: Paths::in_dir(dir),
            dry_run,
            log: Log::default(),
            status: Mutex::new(Status { phase: Phase::Starting, problem: None, last_pass: None, next_pass: None }),
            run_requested: AtomicBool::new(false),
        }
    }

    /// Asks for a pass now, whatever the schedule ("Check now" on the settings page).
    pub fn request_run(&self) {
        self.run_requested.store(true, Ordering::Relaxed);
    }

    /// Whether a pass was asked for since the last time this was called.
    pub fn take_run_request(&self) -> bool {
        self.run_requested.swap(false, Ordering::Relaxed)
    }

    /// What the settings page shows: what the bot is doing, its last pass, each profile's mirrors.
    pub fn report(&self) -> Report {
        let mut mirrors: BTreeMap<String, Vec<MirrorInfo>> = BTreeMap::new();
        // A state file that cannot be read right now only means no mirror is listed until the next poll.
        if let Ok(store) = Store::load(&self.paths.state, true) {
            for saved in store.state.accounts.into_values() {
                let Some(entry) = saved.entry else { continue };
                let sent = saved.posts.values().filter(|note| !note.is_empty()).count();
                mirrors.entry(entry).or_default().push(MirrorInfo { label: saved.label, npub: saved.npub, sent });
            }
        }
        Report { status: lock(&self.status).clone(), log: self.log.lines(), mirrors }
    }

    /// The master secret: `$BOT_SECRET`, else `secret.key` (created on first use).
    fn load_secret(&self) -> Result<SecretKey> {
        let from_env = std::env::var("BOT_SECRET").ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let text = match from_env {
            Some(text) => text,
            None => {
                if !self.paths.secret.exists() {
                    let secret = Keys::generate().secret_key().to_secret_hex();
                    write_private(&self.paths.secret, format!("{secret}\n").as_bytes())
                        .with_context(|| format!("{} cannot be created", self.paths.secret.display()))?;
                    self.log.line("Created secret.key. Back it up: every mirror identity is derived from it.");
                }
                fs::read_to_string(&self.paths.secret)
                    .with_context(|| format!("{} cannot be read", self.paths.secret.display()))?
            }
        };
        // The text is never put in the message: it is the secret.
        SecretKey::parse(text.trim()).map_err(|_| anyhow!("the secret must be 64 hex characters or an nsec"))
    }

    /// One pass over every profile in the settings; false when one of them failed.
    pub async fn pass(&self, config: &Config) -> bool {
        match self.try_pass(config).await {
            Ok(all_good) => all_good,
            Err(error) => {
                self.log.line(format!("{error:#}"));
                false
            }
        }
    }

    async fn try_pass(&self, config: &Config) -> Result<bool> {
        let master = self.load_secret()?;
        let store = Store::load(&self.paths.state, self.dry_run)?;
        let relays: Vec<RelayUrl> = config
            .relays
            .iter()
            .map(|url| RelayUrl::parse(url).with_context(|| format!("relay \"{url}\" is not a valid address")))
            .collect::<Result<_>>()?;
        let client = if self.dry_run { None } else { Some(connect(&relays).await?) };
        let archive = Archive::new()?;
        let mut run = Run { app: self, archive, config, relays, master, store, client, inboxes: HashMap::new() };

        if config.accounts.is_empty() {
            self.log.line("No profile to mirror yet.");
        }
        let mut all_good = true;
        for settings in &config.accounts {
            if let Err(error) = run.mirror_profile(settings).await {
                all_good = false;
                self.log.line(format!("{}: {error:#}", settings.name));
            }
        }
        if let Some(client) = &run.client {
            client.shutdown().await;
        }
        Ok(all_good)
    }

    /// Follows `config.json` for good: a pass when one is due or asked for, the file read again every 2 seconds.
    pub async fn forever(&self) -> ! {
        let mut last_start: Option<OffsetDateTime> = None;
        loop {
            let (config, problem, is_broken) = match read_config(&self.paths.config) {
                Ok(Some(config)) => (Some(config), None, false),
                Ok(None) => (None, Some("No settings yet.".to_owned()), false),
                Err(error) => (None, Some(format!("config.json: {error:#}")), true),
            };
            let now = OffsetDateTime::now_utc();
            let scheduled = config.as_ref().filter(|config| !config.paused && config.every_minutes > 0);
            let next_at = scheduled.map(|config| match last_start {
                Some(start) => start + Duration::from_secs(u64::from(config.every_minutes) * 60),
                None => now,
            });
            {
                let mut status = lock(&self.status);
                if status.problem != problem
                    && let Some(problem) = &problem
                {
                    println!("{problem}");
                }
                status.problem = problem;
                status.next_pass = next_at.and_then(iso);
                status.phase = match &config {
                    None if is_broken => Phase::BrokenSettings,
                    None => Phase::NoSettings,
                    Some(config) if config.paused => Phase::Paused,
                    Some(_) => Phase::Waiting,
                };
            }
            let requested = self.take_run_request();
            if let Some(config) = &config
                && (requested || next_at.is_some_and(|at| now >= at))
            {
                last_start = Some(now);
                lock(&self.status).phase = Phase::Running;
                self.log.clear();
                let ok = self.pass(config).await;
                lock(&self.status).last_pass = iso(OffsetDateTime::now_utc()).map(|at| LastPass { at, ok });
                continue;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

/// A moment as text, the way the settings page and `state.json` hold it.
fn iso(moment: OffsetDateTime) -> Option<String> {
    moment.format(&Rfc3339).ok()
}

/// Opens connections to the relays of the settings. A relay that does not answer is reported when something is
/// sent to it, not here.
async fn connect(relays: &[RelayUrl]) -> Result<Client> {
    install_tls_provider();
    let client = Client::default();
    for url in relays {
        client.add_relay(url).await.with_context(|| format!("relay {url} cannot be used"))?;
    }
    client.connect().and_wait(RELAY_WAIT).await;
    Ok(client)
}

/// The secret key of one X account's mirror: always the same for the same master secret.
fn mirror_keys(master: &SecretKey, account_id: &str) -> Result<Keys> {
    let mut mac = Hmac::<Sha256>::new_from_slice(master.as_secret_bytes()).context("the secret cannot be used")?;
    mac.update(format!("public-feeds.org/x/a/{account_id}").as_bytes());
    let derived = SecretKey::from_slice(&mac.finalize().into_bytes()).context("no key could be derived")?;
    Ok(Keys::new(derived))
}

/// The Nostr note of one archive post, dated like the original. A given post always gives the same note ID, so
/// sending it twice does no harm.
fn note_event(
    post: &Node,
    rendered: &Rendered,
    keys: &Keys,
    relay_hint: &str,
    thread: Option<&Thread>,
) -> Result<Event> {
    let pubkey = keys.public_key().to_hex();
    let mut tags: Vec<Tag> = Vec::new();
    if let Some(thread) = thread {
        tags.push(Tag::parse(["e", thread.root.as_str(), relay_hint, "root", pubkey.as_str()])?);
        if thread.parent != thread.root {
            tags.push(Tag::parse(["e", thread.parent.as_str(), relay_hint, "reply", pubkey.as_str()])?);
        }
        tags.push(Tag::parse(["p", pubkey.as_str()])?);
    }
    for media in &rendered.media {
        let mut imeta = vec!["imeta".to_owned(), format!("url {}", media.url)];
        imeta.extend(media.mime.as_deref().filter(|mime| !mime.is_empty()).map(|mime| format!("m {mime}")));
        tags.push(Tag::parse(imeta)?);
    }
    for hashtag in &rendered.hashtags {
        tags.push(Tag::parse(["t", hashtag.as_str()])?);
    }
    let post_id = x_id(post.id.as_deref().unwrap_or_default());
    tags.push(Tag::parse(["proxy", format!("https://x.com/i/status/{post_id}").as_str(), "web"])?);

    let published = published_ms(post).context("the post has no date")?;
    let seconds = u64::try_from(published.div_euclid(1000)).context("the post is dated before 1970")?;
    EventBuilder::new(Kind::TextNote, rendered.text.as_str())
        .tags(tags)
        .custom_created_at(Timestamp::from_secs(seconds))
        .finalize(keys)
        .context("the note could not be signed")
}

/// A post as an encrypted private message (NIP-17), dated like the original too: sending it again gives the
/// same message ID.
fn private_message(
    keys: &Keys,
    recipient: PublicKey,
    inbox: &RelayUrl,
    text: &str,
    created_at: Timestamp,
) -> Result<Event> {
    let rumor = EventBuilder::new(Kind::PrivateDirectMessage, text)
        .tag(Tag::parse(["p", recipient.to_hex().as_str(), inbox.as_str()])?)
        .custom_created_at(created_at)
        .finalize_unsigned(keys.public_key());
    GiftWrapBuilder::new(recipient, rumor).finalize(keys).context("the private message could not be encrypted")
}

/// One pass: the settings it follows, the connections it uses and what it has done so far.
struct Run<'a> {
    app: &'a App,
    archive: Archive,
    config: &'a Config,
    relays: Vec<RelayUrl>,
    master: SecretKey,
    store: Store,
    /// None in a dry run.
    client: Option<Client>,
    /// Where each recipient receives private messages, looked up once per pass.
    inboxes: HashMap<PublicKey, Vec<RelayUrl>>,
}

impl Run<'_> {
    fn say(&self, text: impl Into<String>) {
        self.app.log.line(text);
    }

    /// Sends an event; true when at least one relay took it.
    async fn send(&self, relays: &[RelayUrl], event: &Event) -> bool {
        let Some(client) = &self.client else {
            self.say(event.as_json());
            return true;
        };
        let taken = match client.send_event(event).to(relays).await {
            Ok(output) => {
                for (relay, reason) in &output.failed {
                    self.say(format!("    {relay}: {reason}"));
                }
                !output.success.is_empty()
            }
            Err(error) => {
                self.say(format!("    {error}"));
                false
            }
        };
        tokio::time::sleep(PAUSE).await;
        taken
    }

    /// Where a person receives private messages: the relays of their kind 10050 list (NIP-17). No list means
    /// they cannot receive any, so none is sent.
    async fn inbox_of(&mut self, recipient: PublicKey) -> Vec<RelayUrl> {
        if let Some(known) = self.inboxes.get(&recipient) {
            return known.clone();
        }
        let mut inbox: Vec<RelayUrl> = Vec::new();
        if let Some(client) = &self.client {
            let filter = Filter::new().kind(Kind::InboxRelays).author(recipient);
            // No answer in time counts as no list.
            if let Ok(lists) = client.fetch_events(filter).timeout(RELAY_WAIT).await
                && let Some(newest) = lists.into_iter().max_by_key(|list| list.created_at)
            {
                inbox = nip17::extract_relay_list(&newest).collect();
            }
            for relay in &inbox {
                // A relay that cannot be added is reported when the message is sent to it.
                let _ = client.add_relay(relay).and_connect().await;
            }
            if !inbox.is_empty() {
                client.connect().and_wait(RELAY_WAIT).await;
            }
        }
        if inbox.is_empty() {
            let address = recipient.to_bech32().unwrap_or_else(|_| recipient.to_hex());
            self.say(format!(
                "  {address} has no private-message relay list (kind 10050) on your relays: no message sent"
            ));
        }
        self.inboxes.insert(recipient, inbox.clone());
        inbox
    }

    /// The mirror's profile and relay list, sent again whenever one of them changes.
    async fn publish_profile(
        &self,
        account: &ArchiveAccount,
        profile: &Person,
        keys: &Keys,
        saved: &mut Saved,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Metadata<'a> {
            name: &'a str,
            display_name: &'a str,
            about: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            picture: Option<&'a str>,
            website: &'a str,
            bot: bool,
        }
        let handle = profile.handle.as_deref().filter(|handle| !handle.is_empty()).map(|handle| format!("@{handle}"));
        let name = profile.name.as_deref().filter(|name| !name.is_empty());
        let label = format!("{} (X mirror)", name.or(handle.as_deref()).unwrap_or("X account"));
        let source = account.page.as_deref().unwrap_or(SITE);
        let mut about = format!(
            "Unofficial, automated mirror of {} on X, copied from the public archive {source}. Not run by {}.",
            handle.as_deref().unwrap_or("an account"),
            name.unwrap_or("the account owner"),
        );
        let summary = html_to_text(profile.summary.as_deref().unwrap_or_default());
        if !summary.is_empty() {
            about.push_str("\n\n");
            about.push_str(&summary);
        }
        let metadata = Metadata {
            name: &label,
            display_name: &label,
            about,
            picture: profile.icon.as_ref().and_then(|icon| icon.url.as_deref()),
            website: source,
            bot: true,
        };
        let content = serde_json::to_string(&metadata).context("the profile could not be written out")?;
        let fingerprint = hex::encode(Sha256::digest(format!("{content}\n{}", self.config.relays.join("\n"))));
        if saved.profile.as_deref() == Some(fingerprint.as_str()) {
            return Ok(());
        }
        let relay_tags =
            self.config.relays.iter().map(|url| Tag::parse(["r", url.as_str()])).collect::<Result<Vec<_>, _>>()?;
        let profile_event = EventBuilder::new(Kind::Metadata, content).finalize(keys)?;
        let relay_list = EventBuilder::new(Kind::RelayList, "").tags(relay_tags).finalize(keys)?;
        let profile_sent = self.send(&self.relays, &profile_event).await;
        let list_sent = self.send(&self.relays, &relay_list).await;
        if profile_sent && list_sent {
            saved.profile = Some(fingerprint);
        }
        Ok(())
    }

    /// Brings up to date every archive account behind one profile of the settings.
    async fn mirror_profile(&mut self, settings: &Account) -> Result<()> {
        for account in self.archive.accounts_of(&settings.name).await? {
            self.mirror_account(settings, &account).await?;
        }
        Ok(())
    }

    /// Brings one archive account's mirror up to date. `settings`: who gets what, and the rules.
    async fn mirror_account(&mut self, settings: &Account, account: &ArchiveAccount) -> Result<()> {
        let archive = self.archive.clone();
        let dry_run = self.app.dry_run;
        let account_id = x_id(&account.iri);
        let keys = mirror_keys(&self.master, account_id)?;
        let address = keys.public_key().to_bech32()?;
        let mut saved = self.store.get(account_id);

        let profile: Person = archive.get_json(&format!("{}/profile.json", account.iri)).await?;
        let label = who(Some(&profile));
        self.say(format!("{label} -> {address}"));
        saved.entry = Some(settings.name.clone());
        saved.label = Some(label);
        saved.npub = Some(address);
        self.publish_profile(account, &profile, &keys, &mut saved).await?;
        self.store.put(account_id, &saved)?;

        let posts_url = format!("{}/posts/latest.json", account.iri);
        let etag = archive.etag_of(&posts_url).await;
        if etag.is_some() && etag == saved.etag {
            self.say("  nothing new");
            return Ok(());
        }
        let (entries, unread) = archive.posts(&posts_url).await?;
        if unread > 0 {
            self.say(format!("  {unread} archive entries could not be read and were skipped"));
        }
        let posts = own_posts(&entries, &account.iri);

        // First time: only the newest `backfill` posts go out, then every later one.
        let after = match saved.after.as_deref().and_then(|after| OffsetDateTime::parse(after, &Rfc3339).ok()) {
            Some(after) => after,
            None => {
                let mut newest_first: Vec<i64> = posts.iter().filter_map(|own| published_ms(own.post)).collect();
                newest_first.sort_unstable_by(|a, b| b.cmp(a));
                let cutoff =
                    usize::try_from(settings.backfill).ok().and_then(|n| newest_first.get(n)).copied().unwrap_or(0);
                let after = OffsetDateTime::from_unix_timestamp_nanos(i128::from(cutoff) * 1_000_000)
                    .context("a post has an impossible date")?;
                saved.after = iso(after);
                after
            }
        };
        let after_ms = after.unix_timestamp_nanos() / 1_000_000;

        let recipients: Vec<PublicKey> =
            settings.dm_to.iter().map(|address| pubkey_of(address)).collect::<Result<_>>()?;
        let relay_hint = self.config.relays.first().map(String::as_str).unwrap_or_default();
        // Post ID -> the note at the top of its thread.
        let mut roots: HashMap<&str, String> = HashMap::new();
        let (mut sent, mut left_out) = (0_usize, 0_usize);
        for own in &posts {
            let post_id = x_id(own.post.id.as_deref().unwrap_or_default());
            let parent_id = own.parent.and_then(|parent| parent.id.as_deref()).map(x_id);
            let parent_note = if own.parent_is_own {
                parent_id.and_then(|id| saved.posts.get(id)).filter(|note| !note.is_empty()).cloned()
            } else {
                None
            };
            let thread = parent_note.map(|parent| Thread {
                root: parent_id.and_then(|id| roots.get(id)).cloned().unwrap_or_else(|| parent.clone()),
                parent,
            });
            let published = published_ms(own.post).unwrap_or_default();
            if !saved.posts.contains_key(post_id) && i128::from(published) > after_ms {
                let rendered = render_post(own.post, &profile, if own.parent_is_own { None } else { own.parent });
                let traits = PostTraits {
                    is_repost: own.post.kind == NodeKind::Announce,
                    is_reply: own.parent.is_some() && !own.parent_is_own,
                };
                if !settings.passes_rules(traits, &rendered.text) {
                    saved.posts.insert(post_id.to_owned(), String::new());
                    left_out += 1;
                    continue;
                }
                let note = note_event(own.post, &rendered, &keys, relay_hint, thread.as_ref())?;
                let mut delivered = settings.notes && self.send(&self.relays, &note).await;
                for recipient in &recipients {
                    if dry_run {
                        let address = recipient.to_bech32()?;
                        self.say(format!("(private message to {address}: same text as the note {})", note.id));
                        continue;
                    }
                    let inbox = self.inbox_of(*recipient).await;
                    let Some(first) = inbox.first() else { continue };
                    let wrapped = private_message(&keys, *recipient, first, &rendered.text, note.created_at)?;
                    if self.send(&inbox, &wrapped).await {
                        delivered = true;
                    }
                }
                if !delivered && !dry_run {
                    bail!("post {post_id} reached no relay and no recipient; it will be tried again on the next pass");
                }
                saved.posts.insert(post_id.to_owned(), note.id.to_hex());
                self.store.put(account_id, &saved)?;
                sent += 1;
                let first_line: String = rendered.text.lines().next().unwrap_or_default().chars().take(70).collect();
                self.say(format!("  sent {} {first_line}", own.post.published.as_deref().unwrap_or_default()));
            }
            let root = thread.map(|thread| thread.root).or_else(|| saved.posts.get(post_id).cloned());
            if let Some(root) = root.filter(|root| !root.is_empty()) {
                roots.insert(post_id, root);
            }
        }
        saved.etag = etag;
        self.store.put(account_id, &saved)?;
        let rules = if left_out > 0 { format!(", {left_out} left out by this profile's rules") } else { String::new() };
        self.say(format!("  {sent} new post{}{rules}", if sent == 1 { "" } else { "s" }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::render::MediaLink;
    use crate::test_dir;

    /// The example secret key of the NIP-19 specification.
    const MASTER: &str = "67dea2ed018072d675f5415ecfaed7d2597555e202d85b3d65ea4e58d2d92ffa";

    fn master() -> SecretKey {
        SecretKey::from_hex(MASTER).expect("a valid key")
    }

    fn post(id: &str) -> Node {
        Node::deserialize(json!({
            "type": "Note", "id": format!("https://public-feeds.org/x/p/{id}"), "published": "2026-01-02T03:04:05.900Z",
            "attributedTo": "https://public-feeds.org/x/a/100", "content": "hello",
        }))
        .expect("a valid entry")
    }

    fn tags_of(event: &Event) -> Vec<Vec<String>> {
        event.tags.iter().map(|tag| tag.as_slice().to_vec()).collect()
    }

    #[test]
    fn each_account_gets_its_own_key_always_the_same_for_the_same_secret() {
        let keys = mirror_keys(&master(), "100").expect("derivable");
        // Pinned: for a given secret, a mirror's address must never change.
        assert_eq!(keys.public_key().to_hex(), "607743c3bb67ae3b2636487fb405add4c9b22dc070f529fe60b5b6ae7de62e83");
        assert_ne!(keys.public_key(), mirror_keys(&master(), "101").expect("derivable").public_key());
        assert_ne!(keys.public_key(), Keys::new(master()).public_key());
    }

    #[test]
    fn a_note_is_dated_like_the_post_and_points_back_to_it() {
        let keys = mirror_keys(&master(), "100").expect("derivable");
        let rendered = Rendered {
            text: "hello #World https://public-feeds.org/media/1/5_0.avif".into(),
            media: vec![MediaLink {
                url: "https://public-feeds.org/media/1/5_0.avif".into(),
                mime: Some("image/avif".into()),
            }],
            hashtags: vec!["world".into()],
        };
        let note = note_event(&post("5"), &rendered, &keys, "wss://relay.example.com", None).expect("signed");
        assert_eq!(note.kind, Kind::TextNote);
        assert_eq!(note.created_at.as_secs(), 1_767_323_045);
        assert_eq!(note.content, rendered.text);
        assert_eq!(
            tags_of(&note),
            [
                vec!["imeta", "url https://public-feeds.org/media/1/5_0.avif", "m image/avif"],
                vec!["t", "world"],
                vec!["proxy", "https://x.com/i/status/5", "web"],
            ]
        );
        assert!(note.verify().is_ok());
        let again = note_event(&post("5"), &rendered, &keys, "wss://relay.example.com", None).expect("signed");
        assert_eq!(note.id, again.id, "the same post gives the same note");
    }

    #[test]
    fn a_reply_in_a_thread_names_the_root_and_its_parent() {
        let keys = mirror_keys(&master(), "100").expect("derivable");
        let pubkey = keys.public_key().to_hex();
        let rendered = Rendered { text: "more".into(), media: vec![], hashtags: vec![] };
        let (root, parent) = ("a".repeat(64), "b".repeat(64));
        let hint = "wss://relay.example.com";

        let deep = Thread { root: root.clone(), parent: parent.clone() };
        let note = note_event(&post("7"), &rendered, &keys, hint, Some(&deep)).expect("signed");
        assert_eq!(
            tags_of(&note)[..3],
            [
                vec!["e", root.as_str(), hint, "root", pubkey.as_str()],
                vec!["e", parent.as_str(), hint, "reply", pubkey.as_str()],
                vec!["p", pubkey.as_str()],
            ]
        );

        let direct = Thread { root: root.clone(), parent: root.clone() };
        let note = note_event(&post("7"), &rendered, &keys, hint, Some(&direct)).expect("signed");
        assert_eq!(
            tags_of(&note)[..2],
            [vec!["e", root.as_str(), hint, "root", pubkey.as_str()], vec!["p", pubkey.as_str()]]
        );
    }

    #[test]
    fn a_private_message_opens_only_for_its_recipient_and_keeps_the_posts_date() {
        let sender = mirror_keys(&master(), "100").expect("derivable");
        let (recipient, stranger) = (Keys::generate(), Keys::generate());
        let inbox = RelayUrl::parse("wss://inbox.example.com").expect("a valid address");
        let wrapped =
            private_message(&sender, recipient.public_key(), &inbox, "hello", Timestamp::from_secs(1_767_323_045))
                .expect("wrapped");
        assert_eq!(wrapped.kind, Kind::GiftWrap);
        assert_ne!(wrapped.pubkey, sender.public_key(), "the wrap does not name the sender");

        let opened = UnwrappedGift::from_gift_wrap(&recipient, &wrapped).expect("opens for the recipient");
        assert_eq!(opened.sender, sender.public_key());
        assert_eq!(opened.rumor.kind, Kind::PrivateDirectMessage);
        assert_eq!(opened.rumor.content, "hello");
        assert_eq!(opened.rumor.created_at.as_secs(), 1_767_323_045);
        assert!(UnwrappedGift::from_gift_wrap(&stranger, &wrapped).is_err());
    }

    #[tokio::test]
    #[ignore = "needs the network: reads one event from a public relay over TLS, sends nothing"]
    async fn a_public_relay_answers_over_tls() {
        let relays = [RelayUrl::parse("wss://relay.damus.io").expect("a valid address")];
        let client = connect(&relays).await.expect("usable");
        let filter = Filter::new().kind(Kind::Metadata).limit(1);
        let events = client.fetch_events(filter).timeout(Duration::from_secs(10)).await.expect("an answer");
        client.shutdown().await;
        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs the network: reads one profile from public-feeds.org"]
    async fn the_archive_answers() {
        let archive = Archive::new().expect("an HTTPS client");
        let accounts = archive.accounts_of("Qualcomm").await.expect("a profile page");
        let profile: Person = archive.get_json(&format!("{}/profile.json", accounts[0].iri)).await.expect("a profile");
        assert!(profile.handle.is_some());
        assert!(archive.etag_of(&format!("{}/posts/latest.json", accounts[0].iri)).await.is_some());
        assert!(
            archive.accounts_of("No_Such_Profile_Here").await.expect_err("missing").to_string().contains("not found")
        );
    }

    #[test]
    fn the_state_file_is_read_back_as_written_and_a_dry_run_writes_nothing() {
        let dir = test_dir("state");
        let path = dir.join("state.json");
        let saved = Saved {
            posts: BTreeMap::from([("5".to_owned(), "abc".to_owned()), ("6".to_owned(), String::new())]),
            ..Saved::default()
        };

        let mut dry = Store::load(&path, true).expect("no file is fine");
        dry.put("100", &saved).expect("kept in memory");
        assert!(!path.exists());

        let mut store = Store::load(&path, false).expect("no file is fine");
        store.put("100", &saved).expect("written");
        let read = Store::load(&path, false).expect("readable").get("100");
        assert_eq!(read.posts, saved.posts);
        assert!(Store::load(&path, false).expect("readable").get("unknown").posts.is_empty());
    }

    #[test]
    fn a_state_file_written_by_the_first_version_is_understood() {
        let dir = test_dir("old-state");
        let path = dir.join("state.json");
        fs::write(&path, r#"{ "accounts": { "100": { "posts": { "5": "abc", "6": "" }, "entry": "Example", "label": "Example Org (@example)", "npub": "npub1x", "profile": "f00", "after": "2026-11-23T21:30:08.000Z", "etag": "\"e\"" } } }"#).expect("writable");
        let saved = Store::load(&path, false).expect("readable").get("100");
        assert_eq!(saved.posts.len(), 2);
        assert_eq!(saved.entry.as_deref(), Some("Example"));
        assert!(OffsetDateTime::parse(saved.after.as_deref().expect("kept"), &Rfc3339).is_ok());
    }

    #[test]
    fn the_report_lists_each_profiles_mirrors_and_what_they_sent() {
        let dir = test_dir("report");
        let app = App::new(&dir, false);
        let mut store = Store::load(&app.paths.state, false).expect("no file is fine");
        let posts = BTreeMap::from([("5".to_owned(), "abc".to_owned()), ("6".to_owned(), String::new())]);
        let saved = Saved {
            posts,
            entry: Some("Example".into()),
            label: Some("Example Org".into()),
            npub: Some("npub1x".into()),
            ..Saved::default()
        };
        store.put("100", &saved).expect("written");
        app.log.line("  1 new post");

        let report = serde_json::to_value(app.report()).expect("serializable");
        assert_eq!(report["phase"], "starting");
        assert_eq!(report["lastPass"], json!(null));
        assert_eq!(report["log"], json!(["  1 new post"]));
        assert_eq!(report["mirrors"], json!({ "Example": [{ "label": "Example Org", "npub": "npub1x", "sent": 1 }] }));
    }
}
