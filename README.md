# public-feeds-nostr

A small bot that copies accounts from the [public-feeds.org](https://public-feeds.org/) archive of
public figures' X/Twitter posts to Nostr, so they can be read through any Nostr relay and client,
without an X account.

For every profile you list, the bot creates one Nostr identity (a "mirror") and sends that profile's
posts as:

- **public notes** that anyone can follow, and/or
- **private messages** to the people you choose.

You decide what it does on a settings page in your browser, or by editing one file, `config.json`.

## Start

With [Nix](https://nixos.org/) (flakes enabled), nothing to install:

```sh
nix run github:sonalder-darlene/public-feeds-nostr
```

or from a copy of this repository: `nix run`. Without Nix, with Rust 1.88 or newer:
`cargo run --release`.

Then open **http://127.0.0.1:8787/**, add a profile, and save. The bot starts working with the saved
settings within seconds, and keeps following them: no restart after a change.

The bot keeps three files in the folder it is started from (or in `$BOT_DIR`): `config.json` (the
settings), `state.json` (what was sent) and `secret.key`.

The first check creates `secret.key`. **Back it up**: every mirror identity is derived from it. Lose it
and the mirrors cannot post any more; leak it and anyone can post as them.

## The settings page

| On the page | In `config.json` | Meaning |
|---|---|---|
| Paused | `paused` | Nothing is checked or sent, except when you press "Check now". |
| Check the archive every … minutes | `everyMinutes` | 60 by default; the archive changes about once a day. 0: only on "Check now". At least 5 otherwise. |
| Relays | `relays` | Where notes are sent. Also where the bot looks up where a person receives private messages. |
| Profiles to mirror | `accounts` | One entry per profile, with the settings below. |

For each profile:

| On the page | In `config.json` | Meaning |
|---|---|---|
| Profile on public-feeds.org | `name` | The name in its page address (`Qualcomm` for `/a/Qualcomm/x.html`), the address itself, or an X numeric user ID. |
| as public notes | `notes` | Publish its posts as public notes. |
| as private messages to | `dmTo` | People (`npub…`) who get each post as a private message. |
| Reposts of other accounts | `reposts` | Untick to leave reposts out. |
| Replies to other people | `replies` | Untick to leave out answers to somebody else's post. |
| Only posts containing | `only` | Words or phrases; a post needs at least one. Empty: every post. |
| Never posts containing | `skip` | Words or phrases; a post with one of them is left out. |
| The first time, send the newest … posts | `backfill` | 0: only posts that appear after the profile was added. |

Words are matched without regard to capitals, anywhere in the post as it would be published (the text
of a repost or of a quoted post counts).

A changed rule applies to posts the bot sees afterwards. A post it has already sent or left out stays
that way.

Under each saved profile the page shows the mirror's Nostr address (`npub…`): that is what people
follow. "What the last check did" shows what was sent, what a rule left out, and any relay that refused.

### Who can open the page

Only a browser on the computer the bot runs on: the page listens on `127.0.0.1` and refuses requests
that come from other websites. It has no password, so anyone who can log into that computer can open
it. To use it from another machine, forward the port over SSH and open the same address there:

```sh
ssh -L 8787:127.0.0.1:8787 you@the-server
```

Do not put it on a public address. The page never shows or sends `secret.key`.

## config.json by hand

The page writes this file; you can write it yourself instead (see `config.example.json`):

```json
{
  "paused": false,
  "everyMinutes": 60,
  "relays": ["wss://relay.damus.io", "wss://nos.lol"],
  "accounts": [
    { "name": "Qualcomm", "notes": true, "dmTo": [], "reposts": true, "replies": true, "only": [], "skip": [], "backfill": 10 }
  ]
}
```

Everything but `relays` and a profile's `name` can be left out; `"accounts": ["Qualcomm"]` is enough for
a profile with the default settings. A running bot reads the file again every two seconds. If the file
has a mistake, the bot stops checking and says what is wrong, in its output and at the top of the page,
until the file is fixed.

## Other ways to run it

```sh
public-feeds-nostr --once       # one check, then exit: for cron or a timer (does nothing while paused)
public-feeds-nostr --dry-run    # one check that prints what would be published; sends and saves nothing
public-feeds-nostr --port 9000  # another port for the settings page
public-feeds-nostr --no-ui      # no settings page
```

With `nix run`, options go after `--`: `nix run . -- --dry-run`. `nix build` puts the program in
`result/bin/public-feeds-nostr`.

- `BOT_DIR=/some/folder` keeps `config.json`, `secret.key` and `state.json` there instead of the
  current folder.
- `BOT_SECRET` (64 hex characters or an `nsec`) replaces `secret.key`.
- A check that fails (archive or relays unreachable) sends what is missing at the next one; with
  `--once` it exits with status 1.
- `state.json` remembers what was sent. Delete it to start over.

## What a post becomes

- A note dated like the original post, with links written in full, images and videos as links to the
  archive's copies, and hashtags as Nostr hashtags.
- A repost starts with `🔁 Name (@handle):`. A quoted post is set below the text, after `↪ Quoting …`.
- A thread by the account stays a thread on Nostr. A reply to somebody else starts with
  `↪ Replying to …` and the post it answers, when the archive has it.
- Every note carries a `proxy` tag ([NIP-48](https://github.com/nostr-protocol/nips/blob/master/48.md))
  with the address of the original post on X.
- The same post always gives the same note, so a check that runs twice does not publish twice.

Each mirror's profile says "X mirror" in its name, says it is unofficial and automated, links to the
archive page, and is flagged as a bot.

## Private messages

Messages use [NIP-17](https://github.com/nostr-protocol/nips/blob/master/17.md) (encrypted, sender and
recipient hidden from relays). A recipient needs a client that supports it and has published their
list of private-message relays (kind 10050) to one of the relays in the settings. If the bot finds no
such list it says so and sends that person nothing.

## Good to know

- Posts arrive up to a day after they were written: that is how often the archive is refreshed.
- Images and videos are not copied: notes link to the files on public-feeds.org.
- The archive states no licence for the posts it holds. You are republishing other people's words under
  identities you control: keep the mirrors clearly labelled, and take one down if asked.
- Some relays refuse notes with old dates or many notes in a short time; the bot reports each refusal
  and carries on as long as one relay accepts.

## Files and tests

One program, written in Rust: `src/main.rs` (options, start-up), `src/bot.rs` (checks, Nostr),
`src/archive.rs` (reading public-feeds.org), `src/render.rs` (archive post → note text),
`src/config.rs` (settings and rules), `src/ui.rs` + `src/ui.html` (the settings page, built into the
program). Nostr through [rust-nostr](https://github.com/rust-nostr/nostr).

```sh
nix flake check     # builds the program and runs its tests
nix develop         # a shell with cargo, clippy, rustfmt and nak
cargo test
```

The tests cover the text conversion, the settings checks and rules, signing and encrypting, and the
settings page's server; they need no network. Two more, run with `cargo test -- --ignored`, only read:
one profile from the archive and one event from a public relay, to check the encrypted connections.

To try the whole bot without touching public relays, run a local relay with
[`nak`](https://github.com/fiatjaf/nak) (`nak serve`, in the dev shell) and put `ws://127.0.0.1:10547`
in the relays.

## Licence

Free software under the GNU General Public License, version 3 or (at your option) any later version.
See [LICENSE](LICENSE). It comes with no warranty.
