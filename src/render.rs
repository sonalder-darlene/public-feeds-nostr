//! Turns archive posts (ActivityStreams JSON, HTML content) into the plain text and tags of a Nostr note.
//! No network, no keys: only text in, text out.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::archive::{Author, Node, NodeKind, Person, SITE};

/// An image or video a note links to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaLink {
    pub url: String,
    pub mime: Option<String>,
}

/// One archive post as Nostr note content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    pub media: Vec<MediaLink>,
    /// Lowercase, without `#`, each once.
    pub hashtags: Vec<String>,
}

/// A post written or reposted by the mirrored account, with the post it answers.
#[derive(Debug, Clone, Copy)]
pub struct OwnPost<'a> {
    pub post: &'a Node,
    /// None at the top of a conversation.
    pub parent: Option<&'a Node>,
    pub parent_is_own: bool,
}

/// Post HTML as plain text: line breaks kept, a link replaced by its full address (the archive shortens the
/// visible one), a @mention, #hashtag or $cashtag kept as written.
pub fn html_to_text(html: &str) -> String {
    decode_entities(&without_markup(html)).trim().to_owned()
}

/// The text of `html` with its tags handled, entities left as they are.
fn without_markup(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else {
            // Not a tag: an unclosed `<` stays as text.
            out.push_str(&rest[start..]);
            return out;
        };
        let tag = &after[..end];
        let mut next = &after[end + 1..];
        if tag.is_empty() {
            out.push_str("<>");
        } else if is_line_break(tag) {
            out.push('\n');
        } else if let Some(href) = anchor_href(tag)
            && let Some(close) = next.to_ascii_lowercase().find("</a>")
        {
            let label = &next[..close];
            if label.starts_with(['@', '#', '$']) {
                out.push_str(&without_markup(label));
            } else {
                if href.starts_with('/') {
                    out.push_str(SITE);
                }
                out.push_str(href);
            }
            next = &next[close + "</a>".len()..];
        }
        // Any other tag is dropped.
        rest = next;
    }
    out.push_str(rest);
    out
}

/// `br`, `br/` or `br /`, in any case.
fn is_line_break(tag: &str) -> bool {
    let name = tag.strip_suffix('/').unwrap_or(tag).trim_end();
    name.eq_ignore_ascii_case("br")
}

/// Whether the inside of a tag is that of a link: `a` then a space.
fn is_anchor(tag: &str) -> bool {
    let mut chars = tag.chars();
    matches!(chars.next(), Some('a' | 'A')) && chars.next().is_some_and(char::is_whitespace)
}

/// The address a link tag points to, when it has one.
fn anchor_href(tag: &str) -> Option<&str> {
    const ATTRIBUTE: &str = "href=\"";
    if !is_anchor(tag) {
        return None;
    }
    // ASCII lowercasing keeps every byte position.
    let value = &tag[tag.to_ascii_lowercase().find(ATTRIBUTE)? + ATTRIBUTE.len()..];
    Some(&value[..value.find('"')?])
}

/// Decodes HTML entities in one pass, so `&amp;lt;` stays `&lt;`.
fn decode_entities(text: &str) -> String {
    // No entity the archive uses is longer; a longer `&…;` stays as written.
    const LONGEST: usize = 10;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.bytes().take(LONGEST).position(|byte| byte == b';');
        match end.and_then(|end| Some((decode_entity(&after[..end])?, end))) {
            Some((decoded, end)) => {
                out.push(decoded);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character an entity stands for: `name` is what stands between `&` and `;`.
fn decode_entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code).filter(|c| *c != '\0');
    }
    match name.to_ascii_lowercase().as_str() {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => None,
    }
}

/// The hashtags linked in a post's HTML, lowercase, without `#`, each once.
pub fn hashtags_of(html: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else { break };
        let tag = &after[..end];
        rest = &after[end + 1..];
        if !is_anchor(tag) {
            continue;
        }
        // A hashtag link holds `#word` and nothing else.
        let Some(label) = rest.strip_prefix('#') else { continue };
        let Some(stop) = label.find('<') else { continue };
        let closes = label[stop..].get(.."</a>".len()).is_some_and(|close| close.eq_ignore_ascii_case("</a>"));
        if stop == 0 || !closes {
            continue;
        }
        let hashtag = decode_entities(&label[..stop]).to_lowercase();
        if !found.contains(&hashtag) {
            found.push(hashtag);
        }
    }
    found
}

/// "Name (@handle)", or whichever of the two is known.
pub fn who(person: Option<&Person>) -> String {
    let name = person.and_then(|p| p.name.as_deref()).filter(|name| !name.is_empty());
    let handle = person.and_then(|p| p.handle.as_deref()).filter(|h| !h.is_empty()).map(|h| format!("@{h}"));
    match (name, handle) {
        (Some(name), Some(handle)) if name != handle => format!("{name} ({handle})"),
        (Some(name), _) => name.to_owned(),
        (None, Some(handle)) => handle,
        (None, None) => "someone".to_owned(),
    }
}

/// The numeric X ID at the end of an archive address.
pub fn x_id(iri: &str) -> &str {
    iri.rsplit('/').next().unwrap_or(iri)
}

/// When a post was published, in milliseconds since 1970; none when the archive gives no usable date.
pub fn published_ms(node: &Node) -> Option<i64> {
    let published = OffsetDateTime::parse(node.published.as_deref()?, &Rfc3339).ok()?;
    i64::try_from(published.unix_timestamp_nanos() / 1_000_000).ok()
}

/// The person behind an author: the mirrored account (`me`) when only its address is given.
fn person_of<'a>(author: Option<&'a Author>, me: &'a Person) -> Option<&'a Person> {
    match author? {
        Author::Iri(_) => Some(me),
        Author::Person(person) => Some(person),
    }
}

fn quoted(text: &str) -> String {
    text.split('\n').map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n")
}

/// A Note's text, then its media addresses, then the post it quotes.
fn note_body(note: &Node, me: &Person) -> (String, Vec<MediaLink>) {
    let mut media: Vec<MediaLink> = note
        .attachment
        .iter()
        .filter_map(|a| {
            Some(MediaLink { url: a.url.clone().filter(|url| !url.is_empty())?, mime: a.media_type.clone() })
        })
        .collect();
    let mut parts = vec![
        html_to_text(note.content.as_deref().unwrap_or_default()),
        media.iter().map(|m| m.url.as_str()).collect::<Vec<_>>().join("\n"),
    ];
    match note.quote.as_deref() {
        Some(quote) if quote.kind == NodeKind::Tombstone => {
            let link = quote.url.as_deref().map(|url| format!(": {url}")).unwrap_or_default();
            parts.push(format!("↪ Quoting a post that is not in the archive{link}"));
        }
        Some(quote) => {
            let (text, inner_media) = note_body(quote, me);
            parts.push(format!("↪ Quoting {}:\n{}", who(person_of(quote.attributed_to.as_ref(), me)), quoted(&text)));
            media.extend(inner_media);
        }
        None => {}
    }
    parts.retain(|part| !part.is_empty());
    (parts.join("\n\n"), media)
}

/// What a reply answers, when that post is not one the mirror publishes.
fn reply_context(parent: &Node, me: &Person) -> Option<String> {
    if parent.kind == NodeKind::Tombstone {
        return parent.url.as_deref().map(|url| format!("↪ Replying to {url}"));
    }
    let original = if parent.kind == NodeKind::Announce { parent.object.as_deref().unwrap_or(parent) } else { parent };
    let author = who(person_of(original.attributed_to.as_ref(), me));
    let text = html_to_text(original.content.as_deref().unwrap_or_default());
    Some(if text.is_empty() {
        format!("↪ Replying to {author}")
    } else {
        format!("↪ Replying to {author}:\n{}", quoted(&text))
    })
}

/// One archive post (a Note, or an Announce: a repost) as Nostr note content. `me`: the mirrored account.
/// `reply_to`: the post it answers, given only when the reader will not see that post as the parent of this
/// one (somebody else's, or not archived).
pub fn render_post(post: &Node, me: &Person, reply_to: Option<&Node>) -> Rendered {
    let is_repost = post.kind == NodeKind::Announce;
    let note = if is_repost { post.object.as_deref().unwrap_or(post) } else { post };
    let (body, media) = note_body(note, me);
    let head = if is_repost {
        Some(format!("🔁 {}:", who(person_of(note.attributed_to.as_ref(), me))))
    } else {
        reply_to.and_then(|parent| reply_context(parent, me))
    };
    let text = head.into_iter().chain(Some(body)).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    Rendered { text, media, hashtags: hashtags_of(note.content.as_deref().unwrap_or_default()) }
}

/// Every post of an archive page written or reposted by `account_iri`, with the post it answers, oldest first:
/// X IDs grow with time, so a post always comes after its parent.
pub fn own_posts<'a>(entries: &'a [Node], account_iri: &str) -> Vec<OwnPost<'a>> {
    fn is_by(author: Option<&Author>, iri: &str) -> bool {
        matches!(author, Some(Author::Iri(by)) if by == iri)
    }
    fn is_own(node: &Node, iri: &str) -> bool {
        match node.kind {
            NodeKind::Note => is_by(node.attributed_to.as_ref(), iri),
            NodeKind::Announce => is_by(node.actor.as_ref(), iri) && node.object.is_some(),
            NodeKind::Tombstone | NodeKind::Other => false,
        }
    }
    fn walk<'a>(node: &'a Node, parent: Option<&'a Node>, iri: &str, found: &mut Vec<OwnPost<'a>>) {
        if is_own(node, iri) && node.id.is_some() && published_ms(node).is_some() {
            found.push(OwnPost { post: node, parent, parent_is_own: parent.is_some_and(|p| is_own(p, iri)) });
        }
        for reply in node.replies.iter().flat_map(|replies| &replies.ordered_items) {
            walk(reply, Some(node), iri, found);
        }
    }
    let mut found = Vec::new();
    for entry in entries {
        walk(entry, None, account_iri, &mut found);
    }
    // Numbers of different lengths, kept as text: the shorter one is the smaller one.
    found.sort_by(|a, b| {
        let (a, b) = (x_id(a.post.id.as_deref().unwrap_or_default()), x_id(b.post.id.as_deref().unwrap_or_default()));
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    });
    found
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::*;

    const ME: &str = "https://public-feeds.org/x/a/100";

    fn me() -> Person {
        Person { name: Some("Example Org".into()), handle: Some("example".into()), ..Person::default() }
    }

    fn other() -> Value {
        json!({ "type": "Person", "id": "https://public-feeds.org/x/a/200", "name": "Ada", "preferredUsername": "ada" })
    }

    /// A post of the mirrored account, with `extra` fields set or replaced.
    fn post(id: u64, extra: Value) -> Value {
        let mut note = json!({
            "type": "Note", "id": format!("https://public-feeds.org/x/p/{id}"), "published": "2026-01-02T03:04:05.000Z",
            "attributedTo": ME, "content": format!("post {id}"),
        });
        for (key, value) in extra.as_object().into_iter().flatten() {
            if value.is_null() {
                note.as_object_mut().expect("an object").remove(key);
            } else {
                note[key] = value.clone();
            }
        }
        note
    }

    fn node(value: Value) -> Node {
        Node::deserialize(value).expect("a valid entry")
    }

    fn text_of(post: Value, reply_to: Option<Value>) -> String {
        render_post(&node(post), &me(), reply_to.map(node).as_ref()).text
    }

    #[test]
    fn links_become_full_addresses_mentions_and_hashtags_stay_as_written() {
        let html = r#"Read <a href="https://example.com/a/long/path?x=1&amp;y=2">example.com/a/long/pa…</a><br>by <a href="https://x.com/ada">@ada</a> <a href="/t/news">#News</a> <a href="https://x.com/search?q=%24EXM">$EXM</a>"#;
        assert_eq!(html_to_text(html), "Read https://example.com/a/long/path?x=1&y=2\nby @ada #News $EXM");
    }

    #[test]
    fn a_link_relative_to_the_archive_gets_the_archive_host() {
        assert_eq!(
            html_to_text(r#"<a href="/a/Example/x.html">profile</a>"#),
            "https://public-feeds.org/a/Example/x.html"
        );
    }

    #[test]
    fn entities_are_decoded_once_and_other_markup_is_dropped() {
        assert_eq!(
            html_to_text("1 &lt; 2 &amp;&amp; &quot;ok&quot; &#39;x&#x27; &amp;lt; <b>bold</b> &unknown;"),
            "1 < 2 && \"ok\" 'x' &lt; bold &unknown;"
        );
        assert_eq!(html_to_text(""), "");
        assert_eq!(html_to_text("a<br/>b<BR />c"), "a\nb\nc");
        assert_eq!(html_to_text("2 < 3 &amp 4 &#xD800; &#0; é"), "2 < 3 &amp 4 &#xD800; &#0; é");
    }

    #[test]
    fn hashtags_are_lowercase_and_listed_once() {
        assert_eq!(
            hashtags_of(
                r##"<a href="/t/ai">#AI</a> and <a href="/t/ai">#ai</a> <a href="https://x.com/ada">@ada</a>"##
            ),
            ["ai"]
        );
        assert!(hashtags_of("#plain text, <b>#bold</b>").is_empty());
    }

    #[test]
    fn who_uses_what_is_known_of_a_person() {
        let person = |name: Option<&str>, handle: Option<&str>| Person {
            name: name.map(Into::into),
            handle: handle.map(Into::into),
            ..Person::default()
        };
        assert_eq!(who(Some(&person(Some("Ada"), Some("ada")))), "Ada (@ada)");
        assert_eq!(who(Some(&person(None, Some("ada")))), "@ada");
        assert_eq!(who(Some(&person(Some("Ada"), None))), "Ada");
        assert_eq!(who(None), "someone");
    }

    #[test]
    fn a_plain_post_is_its_text_then_its_media_addresses() {
        let rendered = render_post(
            &node(post(
                1,
                json!({
                    "content": r##"Hello <a href="/t/world">#world</a>"##,
                    "attachment": [
                        { "type": "Image", "url": "https://public-feeds.org/media/1/1_0.avif", "mediaType": "image/avif" },
                        { "type": "Video", "url": "https://public-feeds.org/media/1/1_1.mp4", "mediaType": "video/mp4" },
                    ],
                }),
            )),
            &me(),
            None,
        );
        assert_eq!(
            rendered.text,
            "Hello #world\n\nhttps://public-feeds.org/media/1/1_0.avif\nhttps://public-feeds.org/media/1/1_1.mp4"
        );
        let kinds: Vec<_> = rendered.media.iter().map(|m| m.mime.as_deref()).collect();
        assert_eq!(kinds, [Some("image/avif"), Some("video/mp4")]);
        assert_eq!(rendered.hashtags, ["world"]);
    }

    #[test]
    fn a_media_only_post_has_no_leading_blank_lines() {
        let media_only = post(
            1,
            json!({ "content": null, "attachment": [{ "type": "Image", "url": "https://public-feeds.org/media/1/1_0.avif" }] }),
        );
        assert_eq!(text_of(media_only, None), "https://public-feeds.org/media/1/1_0.avif");
    }

    #[test]
    fn a_repost_names_the_original_author() {
        let repost = json!({
            "type": "Announce", "id": "https://public-feeds.org/x/p/5", "published": "2026-01-03T00:00:00.000Z", "actor": ME,
            "object": post(4, json!({ "attributedTo": other(), "content": "original words" })),
        });
        assert_eq!(text_of(repost, None), "🔁 Ada (@ada):\n\noriginal words");
    }

    #[test]
    fn a_quoted_post_is_set_below_with_its_media() {
        let quote = post(
            2,
            json!({
                "attributedTo": other(), "content": "line one<br>line two",
                "attachment": [{ "type": "Image", "url": "https://public-feeds.org/media/2/2_0.avif", "mediaType": "image/avif" }],
            }),
        );
        let rendered = render_post(&node(post(3, json!({ "content": "My take", "quote": quote }))), &me(), None);
        assert_eq!(
            rendered.text,
            "My take\n\n↪ Quoting Ada (@ada):\n> line one\n> line two\n> \n> https://public-feeds.org/media/2/2_0.avif"
        );
        assert_eq!(rendered.media.len(), 1);
    }

    #[test]
    fn a_quoted_post_missing_from_the_archive_is_linked() {
        let quote =
            json!({ "type": "Tombstone", "id": "https://public-feeds.org/x/p/2", "url": "https://x.com/i/status/2" });
        assert_eq!(
            text_of(post(3, json!({ "content": "Look", "quote": quote })), None),
            "Look\n\n↪ Quoting a post that is not in the archive: https://x.com/i/status/2"
        );
    }

    #[test]
    fn a_reply_shows_what_it_answers_when_that_post_is_somebody_elses_or_missing() {
        let reply = || post(9, json!({ "content": "Agreed" }));
        let theirs = post(8, json!({ "attributedTo": other(), "content": "A claim" }));
        assert_eq!(text_of(reply(), Some(theirs)), "↪ Replying to Ada (@ada):\n> A claim\n\nAgreed");
        let missing = json!({ "type": "Tombstone", "url": "https://x.com/i/status/8" });
        assert_eq!(text_of(reply(), Some(missing)), "↪ Replying to https://x.com/i/status/8\n\nAgreed");
        assert_eq!(text_of(reply(), Some(json!({ "type": "Tombstone" }))), "Agreed");
        assert_eq!(text_of(reply(), None), "Agreed");
    }

    #[test]
    fn the_date_of_a_post_is_read_to_the_millisecond() {
        assert_eq!(published_ms(&node(post(1, json!({ "published": "1970-01-01T00:00:01.500Z" })))), Some(1500));
        assert_eq!(published_ms(&node(post(1, json!({ "published": "yesterday" })))), None);
        assert_eq!(published_ms(&node(post(1, json!({ "published": null })))), None);
    }

    #[test]
    fn own_posts_keeps_the_accounts_posts_oldest_first_with_their_parents() {
        let replies = |items: Value| json!({ "type": "OrderedCollection", "orderedItems": items });
        let entries: Vec<Node> = [
            post(1000, json!({})), // longer ID: newer than 999
            post(30, json!({ "replies": replies(json!([
                post(31, json!({ "replies": replies(json!([post(40, json!({}))])) })),
                post(35, json!({ "attributedTo": other(), "replies": replies(json!([post(36, json!({}))])) })),
            ])) })),
            json!({ "type": "Tombstone", "id": "https://public-feeds.org/x/p/20", "replies": replies(json!([post(21, json!({}))])) }),
            json!({
                "type": "Announce", "id": "https://public-feeds.org/x/p/999", "published": "2026-01-03T00:00:00.000Z",
                "actor": ME, "object": post(5, json!({ "attributedTo": other() })),
            }),
            post(7, json!({ "published": null })), // undated: left out
        ]
        .into_iter()
        .map(node)
        .collect();

        fn id(node: Option<&Node>) -> Option<&str> {
            node.and_then(|n| n.id.as_deref()).map(x_id)
        }
        let found: Vec<_> =
            own_posts(&entries, ME).iter().map(|own| (id(Some(own.post)), id(own.parent), own.parent_is_own)).collect();
        assert_eq!(
            found,
            [
                (Some("21"), Some("20"), false),
                (Some("30"), None, false),
                (Some("31"), Some("30"), true),
                (Some("36"), Some("35"), false),
                (Some("40"), Some("31"), true),
                (Some("999"), None, false),
                (Some("1000"), None, false),
            ]
        );
        assert!(own_posts(&[], ME).is_empty());
    }
}
