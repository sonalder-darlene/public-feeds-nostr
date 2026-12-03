//! The public-feeds.org archive: the shape of its JSON files (ActivityStreams) and how they are fetched.
//!
//! The site has no API. Its pages are built from static files, read here the same way: a profile page lists its
//! accounts in `accounts.json`; each account has a `profile.json` and a `posts/latest.json`, one entry per
//! conversation with the rest of the conversation nested in `replies`.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// Where the archive lives.
pub const SITE: &str = "https://public-feeds.org";

const USER_AGENT: &str = concat!("public-feeds-nostr/", env!("CARGO_PKG_VERSION"));

/// Chooses the TLS implementation for every encrypted connection of the program, to the archive and to relays.
/// The libraries in use bring two (aws-lc and ring) and rustls refuses to pick one by itself. Calling this
/// more than once is fine.
pub fn install_tls_provider() {
    // An error only means a provider is installed already.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// An account as the archive describes it: the mirrored one (`profile.json`) or the author of a quoted post.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Person {
    pub name: Option<String>,
    #[serde(rename = "preferredUsername")]
    pub handle: Option<String>,
    pub icon: Option<Icon>,
    pub summary: Option<String>,
}

/// A profile picture.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Icon {
    pub url: Option<String>,
}

/// Who wrote a post: the mirrored account itself is given by its address only, anyone else in full.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Author {
    Iri(String),
    Person(Person),
}

/// What an entry of a conversation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum NodeKind {
    /// A post.
    Note,
    /// A repost: `actor` reposted `object`.
    Announce,
    /// A post the archive does not hold.
    Tombstone,
    #[serde(other)]
    Other,
}

/// An image or a video attached to a post.
#[derive(Debug, Clone, Deserialize)]
pub struct Media {
    pub url: Option<String>,
    #[serde(rename = "mediaType")]
    pub media_type: Option<String>,
}

/// The answers to a post.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Replies {
    #[serde(default, rename = "orderedItems")]
    pub ordered_items: Vec<Node>,
}

/// One entry of a conversation: a post, a repost, or a placeholder for a missing post.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    #[serde(rename = "type")]
    pub kind: NodeKind,
    pub id: Option<String>,
    pub published: Option<String>,
    /// Where a missing post can be seen on X.
    pub url: Option<String>,
    pub attributed_to: Option<Author>,
    pub actor: Option<Author>,
    pub content: Option<String>,
    #[serde(default)]
    pub attachment: Vec<Media>,
    pub quote: Option<Box<Node>>,
    pub object: Option<Box<Node>>,
    pub replies: Option<Replies>,
}

/// One X account in the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveAccount {
    /// Its address in the archive, ending with its X numeric ID.
    pub iri: String,
    /// The profile page it was found on; none when it was named by its X ID.
    pub page: Option<String>,
}

/// Reads the archive over HTTPS.
#[derive(Debug, Clone)]
pub struct Archive {
    http: reqwest::Client,
}

impl Archive {
    /// # Errors
    /// When the HTTPS client cannot be set up, for instance where the system has no certificate store.
    pub fn new() -> Result<Self> {
        install_tls_provider();
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .build()
            .context("the HTTPS client could not start")?;
        Ok(Self { http })
    }

    /// The JSON file at `url`.
    ///
    /// # Errors
    /// When the file is missing, cannot be fetched or is not the JSON expected.
    pub async fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let res = self.http.get(url).send().await.with_context(|| format!("{url}: no answer"))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("not found on public-feeds.org: check the profile name");
        }
        if !res.status().is_success() {
            bail!("{url}: HTTP {}", res.status().as_u16());
        }
        res.json().await.with_context(|| format!("{url}: not the JSON expected"))
    }

    /// The archive's version stamp of a file, to skip downloading an unchanged one. The server does not answer
    /// `If-None-Match`, so the stamp is asked for on its own.
    pub async fn etag_of(&self, url: &str) -> Option<String> {
        let res = self.http.head(url).send().await.ok()?;
        if !res.status().is_success() {
            return None;
        }
        Some(res.headers().get(reqwest::header::ETAG)?.to_str().ok()?.to_owned())
    }

    /// The archive accounts behind a profile name: an X numeric ID, or the name of a profile page
    /// ("Qualcomm" in `/a/Qualcomm/x.html`), which can list several accounts.
    ///
    /// # Errors
    /// When the profile page does not exist or cannot be fetched.
    pub async fn accounts_of(&self, name: &str) -> Result<Vec<ArchiveAccount>> {
        #[derive(Deserialize)]
        struct Listed {
            #[serde(default)]
            items: Vec<String>,
        }
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(vec![ArchiveAccount { iri: format!("{SITE}/x/a/{name}"), page: None }]);
        }
        let base = format!("{SITE}/a/{}", encode_path_segment(name));
        let listed: Listed = self.get_json(&format!("{base}/accounts.json")).await?;
        let prefix = format!("{SITE}/x/a/");
        Ok(listed
            .items
            .into_iter()
            .filter(|iri| iri.starts_with(&prefix))
            .map(|iri| ArchiveAccount { iri, page: Some(format!("{base}/x.html")) })
            .collect())
    }

    /// The conversations of an account's `posts/latest.json`, newest first. An entry the bot cannot read is left
    /// out and counted, so one odd post does not stop the others.
    ///
    /// # Errors
    /// When the file cannot be fetched or is not JSON.
    pub async fn posts(&self, url: &str) -> Result<(Vec<Node>, usize)> {
        let page: serde_json::Value = self.get_json(url).await?;
        Ok(nodes_of(&page))
    }
}

/// The entries of a posts page that can be read, and how many could not.
pub fn nodes_of(page: &serde_json::Value) -> (Vec<Node>, usize) {
    let items = page.get("orderedItems").and_then(|v| v.as_array()).map_or(&[][..], Vec::as_slice);
    let nodes: Vec<Node> = items.iter().filter_map(|item| Node::deserialize(item).ok()).collect();
    let unread = items.len() - nodes.len();
    (nodes, unread)
}

/// A page name as one path segment of an address (what `encodeURIComponent` gives in a browser).
fn encode_path_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn page_names_are_encoded_like_a_browser_does() {
        assert_eq!(encode_path_segment("Qatar_Foundation"), "Qatar_Foundation");
        assert_eq!(encode_path_segment("Beyoncé"), "Beyonc%C3%A9");
        assert_eq!(encode_path_segment("AC/DC"), "AC%2FDC");
        assert_eq!(encode_path_segment("a b?c"), "a%20b%3Fc");
    }

    #[test]
    fn an_entry_that_cannot_be_read_is_left_out_and_counted() {
        let page = json!({ "orderedItems": [
            { "type": "Note", "id": "https://public-feeds.org/x/p/1", "content": "fine" },
            { "type": "Note", "attachment": "not a list" },
            "not an entry",
            { "type": "Something new", "id": "https://public-feeds.org/x/p/2" },
        ]});
        let (nodes, unread) = nodes_of(&page);
        assert_eq!(nodes.len(), 2);
        assert_eq!(unread, 2);
        assert_eq!(nodes[1].kind, NodeKind::Other);
        assert_eq!(nodes_of(&json!({})).0.len(), 0);
    }

    #[test]
    fn an_author_is_an_address_or_a_person() {
        let (nodes, _) = nodes_of(&json!({ "orderedItems": [
            { "type": "Note", "attributedTo": "https://public-feeds.org/x/a/100" },
            { "type": "Note", "attributedTo": { "type": "Person", "name": "Ada", "preferredUsername": "ada" } },
        ]}));
        assert!(matches!(&nodes[0].attributed_to, Some(Author::Iri(iri)) if iri.ends_with("/100")));
        assert!(matches!(&nodes[1].attributed_to, Some(Author::Person(p)) if p.handle.as_deref() == Some("ada")));
    }
}
