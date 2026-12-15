//! `capture agent`: enrol a program, list them, and print what a harness needs
//! (an-agent-keeps-notes-through-the-cli D1, D6).
//!
//! # Printed, never installed
//!
//! `instructions` writes nothing outside its own output, for the reason
//! `shell-init` does not edit `~/.zshrc`: a program that sets up its own
//! permissions silently is one you cannot tell to stop. The person reads what
//! it would allow and puts it where they choose.

use capture_store::{Result, StorePaths, agents};

use crate::args::InstructionsPart as Part;
use crate::json::{Json, View, answer, arr, obj};

/// Enrol `name` on this device.
pub fn add(paths: &StorePaths, name: &str) -> Result<()> {
    let made = agents::add(paths, name)?;
    say!("{} is enrolled as an agent on this device.", made.name);
    say!("Its key stays here: on another device, enrol an agent there under another name.");
    say!();
    say!(
        "Write as it with:  CAPTURE_AS={} capture page new \"Build notes\"",
        made.name
    );
    say!("What it writes stays out of your timeline and review, and says who wrote it.");
    say!("Stop it at any time:  capture retire {}", made.name);
    say!();
    say!(
        "For a harness:  capture agent instructions --name {}",
        made.name
    );
    Ok(())
}

struct Agents(Vec<agents::Agent>);

impl View for Agents {
    fn json(&self) -> Json {
        arr(self.0.iter().map(|a| {
            let agents::Agent {
                name,
                pubkey,
                retired,
                here,
            } = a;
            obj([
                ("name", name.into()),
                ("key", hex(&pubkey[..8]).into()),
                ("retired", (*retired).into()),
                ("here", (*here).into()),
            ])
        }))
    }

    fn prose(&self) {
        if self.0.is_empty() {
            say!("No agents. Enrol one with:  capture agent add <name>");
            return;
        }
        for a in &self.0 {
            let state = if a.retired {
                "retired — cannot write"
            } else if a.here {
                "can write from this device"
            } else {
                "enrolled on another device"
            };
            say!("{:<16} {}  {state}", a.name, hex(&a.pubkey[..8]));
        }
    }
}

/// Who a write from here would sign as: the agent `CAPTURE_AS` names, or the
/// person. What a skill that names no agent runs before its first write, so a
/// harness that forgot to set `CAPTURE_AS` finds out before it signs as the
/// person (agent-use feedback 1, 13).
pub fn whoami(paths: &StorePaths, json: bool) -> Result<()> {
    let Some(name) = paths.acting.clone() else {
        answer(&Whoami::Person, json);
        return Ok(());
    };
    let state = agents::list(paths)?.into_iter().find(|a| a.name == name);
    answer(
        &match state {
            Some(a) if a.here && !a.retired => Whoami::Agent(name),
            Some(a) if a.retired => Whoami::Cannot(name, "is retired"),
            Some(_) => Whoami::Cannot(name, "is enrolled on another device, not this one"),
            None => Whoami::Cannot(name, "is not an enrolled agent"),
        },
        json,
    );
    Ok(())
}

enum Whoami {
    Person,
    Agent(String),
    Cannot(String, &'static str),
}

impl View for Whoami {
    fn json(&self) -> Json {
        match self {
            Whoami::Person => obj([
                ("as", "person".into()),
                ("agent", Json::Null),
                ("can_write", true.into()),
            ]),
            Whoami::Agent(n) => obj([
                ("as", "agent".into()),
                ("agent", n.into()),
                ("can_write", true.into()),
            ]),
            Whoami::Cannot(n, why) => obj([
                ("as", "agent".into()),
                ("agent", n.into()),
                ("can_write", false.into()),
                ("why", (*why).into()),
            ]),
        }
    }

    fn prose(&self) {
        match self {
            Whoami::Person => {
                say!("the person: CAPTURE_AS is not set, so a write here signs as you.");
            }
            Whoami::Agent(n) => say!("the agent {n}: writes here sign as {n}."),
            Whoami::Cannot(n, why) => {
                say!("CAPTURE_AS={n}, but {n} {why}, so its writes are refused.")
            }
        }
    }
}

/// What an agent wrote, newest first (agent-use feedback 4).
///
/// An agent's notes are kept out of the timeline and review on purpose, which
/// left the person no list of them: `capture log` answers per note only. Read
/// from the log rather than the projection, so an edit an agent made to one of
/// the person's own notes is listed too, not only the notes it started.
pub fn log(paths: &StorePaths, name: &str, json: bool) -> Result<()> {
    use capture_core::event::Kind;
    let log = capture_store::log::Log::open_read(&paths.events)?;
    let events = log.all()?;
    let roster = capture_core::roster::build(&events);
    let Some(key) = roster
        .agents
        .iter()
        .find_map(|(k, n)| (n == name).then_some(*k))
    else {
        return Err(capture_store::Error::NotFound(format!("agent {name}")));
    };
    let devs: Vec<_> = roster
        .origins
        .iter()
        .filter_map(|(d, k)| (*k == key).then_some(*d))
        .collect();

    // One row per note: when the agent last touched it, how many times, and
    // whether it started it.
    let mut touched: std::collections::BTreeMap<[u8; 32], Touched> = Default::default();
    for e in events.iter().filter(|e| devs.contains(&e.header.dev)) {
        let (tgt, started) = if e.header.kind == Kind::CAPTURE {
            (e.header.id(), true)
        } else if let Some(t) = e.header.tgt {
            (t, false)
        } else {
            continue;
        };
        let t = touched.entry(tgt.0).or_insert(Touched {
            tgt,
            last: 0,
            writes: 0,
            started: false,
        });
        t.last = t.last.max(e.header.hlc.wall);
        // Writes of text; naming, filing and tagging touch the note too but
        // are not what "it wrote this twice" means.
        if e.header.kind == Kind::CAPTURE || e.header.kind == Kind::EDIT {
            t.writes += 1;
        }
        t.started |= started;
    }

    let state = crate::read::open(paths)?;
    let mut rows = Vec::new();
    for t in touched.into_values() {
        let Some(n) = state.note(&t.tgt)? else {
            continue;
        };
        rows.push(Wrote {
            name: n.alias.clone().unwrap_or_else(|| n.slug.clone()),
            first_line: n
                .text
                .as_deref()
                .and_then(|x| x.lines().next())
                .unwrap_or("")
                .to_string(),
            by_agent: n.by.as_deref() == Some(name),
            redacted: n.redacted_at.is_some(),
            t,
        });
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.t.last));
    answer(
        &AgentLog {
            name: name.to_string(),
            rows,
        },
        json,
    );
    Ok(())
}

struct Touched {
    tgt: capture_core::EventId,
    last: u64,
    writes: usize,
    started: bool,
}

struct Wrote {
    name: String,
    first_line: String,
    /// The note is the agent's (it started it), as `show` reports `by`.
    by_agent: bool,
    redacted: bool,
    t: Touched,
}

struct AgentLog {
    name: String,
    rows: Vec<Wrote>,
}

impl View for AgentLog {
    fn json(&self) -> Json {
        arr(self.rows.iter().map(|r| {
            obj([
                ("name", r.name.as_str().into()),
                ("first_line", r.first_line.as_str().into()),
                ("started", r.t.started.into()),
                ("theirs", r.by_agent.into()),
                ("writes", r.t.writes.into()),
                ("last", r.t.last.into()),
                ("redacted", r.redacted.into()),
            ])
        }))
    }

    fn prose(&self) {
        if self.rows.is_empty() {
            say!("{} has written nothing.", self.name);
            return;
        }
        let width = self
            .rows
            .iter()
            .map(|r| r.name.chars().count())
            .max()
            .unwrap_or(0)
            .min(40);
        let zone =
            capture_time::Zone::new(&crate::read::local_zone()).unwrap_or_else(crate::read::utc);
        for r in &self.rows {
            let what = if r.t.started { "started" } else { "edited " };
            let day = capture_time::civil_date(r.t.last as i64, zone);
            say!(
                "{day}  {what}  {:<width$}  {}{}",
                r.name,
                r.first_line,
                if r.t.writes > 1 {
                    format!("  ({} writes)", r.t.writes)
                } else {
                    String::new()
                }
            );
        }
    }
}

/// Every agent the roster knows.
pub fn list(paths: &StorePaths, json: bool) -> Result<()> {
    answer(&Agents(agents::list(paths)?), json);
    Ok(())
}

/// Print what a harness needs, or check what it has.
///
/// `name` is the agent's when one is given. Without it the skill names no
/// agent and writes with plain `capture`, relying on the harness to set
/// `CAPTURE_AS` in its environment, so one skill folder serves every harness
/// that reads it (agent-use feedback 13).
pub fn instructions(name: Option<&str>, part: &Part) -> Result<()> {
    if let Some(n) = name {
        agents::check_name(n)?;
    }
    match part {
        Part::Skill => emit!("{}", skill_file(name)),
        Part::Snippet => emit!("{}", snippet(name)),
        Part::Allowlist => {
            let Some(n) = name else {
                return Err(capture_store::Error::Usage(
                    "the allowlist names the agent: agent instructions --allowlist --name <name>"
                        .into(),
                ));
            };
            say!("{}", allowlist(n).render());
        }
        Part::Check(path) => {
            let installed = read_skill(path)?;
            match generated_part(&installed) {
                None => {
                    return Err(capture_store::Error::Usage(format!(
                        "{path} has no generated part between capture's markers; \
                         it was written by hand or by a capture before 0.1.1. \
                         Print a fresh one with: capture agent instructions --skill"
                    )));
                }
                Some(g) if g == body(name) => say!("{path} is up to date."),
                Some(_) => {
                    return Err(capture_store::Error::Conflict(format!(
                        "{path} differs from what this capture prints. Your edits outside \
                         the markers are kept by: capture agent instructions --merge {path}{} > {path}.new",
                        name.map(|n| format!(" --name {n}")).unwrap_or_default()
                    )));
                }
            }
        }
        Part::Merge(path) => {
            let installed = read_skill(path)?;
            match replace_generated(&installed, &body(name)) {
                Some(merged) => emit!("{merged}"),
                None => {
                    return Err(capture_store::Error::Usage(format!(
                        "{path} has no generated part between capture's markers to replace"
                    )));
                }
            }
        }
        Part::All => {
            say!("Everything an agent reads from the archive is sent to its model provider.");
            say!("You chose that; keep it in mind before pasting anything onward.");
            say!();
            say!("---- SKILL.md (e.g. ~/.agents/skills/capture-notes/SKILL.md) ----");
            say!("     alone: capture agent instructions --skill");
            emit!("{}", skill_file(name));
            say!();
            say!("---- for the harness's global AGENTS.md or CLAUDE.md ----");
            say!("     alone: capture agent instructions --snippet");
            emit!("{}", snippet(name));
            say!();
            match name {
                Some(n) => {
                    say!("---- Claude Code: .claude/settings.json (merge into it) ----");
                    say!("     alone: capture agent instructions --allowlist --name {n}");
                    say!("{}", allowlist(n).render());
                    say!();
                    // Found running the skill headless (2026-11-15): every
                    // command was refused, read-only ones too, and the only
                    // sign was in stderr.
                    say!(
                        "Claude Code ignores a project's allow rules until that folder is trusted:"
                    );
                    say!(
                        "open it once with `claude` and accept the trust prompt, or pass the file"
                    );
                    say!("with `claude --settings .claude/settings.json`.");
                }
                None => {
                    say!("---- the harness's environment ----");
                    say!("Set CAPTURE_AS=<the agent's name> wherever the harness keeps its");
                    say!("environment, so its writes sign as the agent. For Claude Code that is");
                    say!(
                        "the \"env\" of settings.json: capture agent instructions --allowlist --name <name>"
                    );
                }
            }
            say!();
            say!("Keep your own edits outside the markers in SKILL.md; after an upgrade,");
            say!("capture agent instructions --check <SKILL.md> says whether it is current.");
        }
    }
    Ok(())
}

fn read_skill(path: &str) -> Result<String> {
    std::fs::read_to_string(path)
        .map_err(|e| capture_store::Error::Usage(format!("cannot read {path}: {e}")))
}

/// Where the generated part of SKILL.md begins and ends. Everything outside
/// them — the description above all — is the person's to change, and
/// `--merge` keeps it (agent-use feedback 12).
const BEGIN: &str = "<!-- capture agent instructions: generated part. Edit outside these markers; \
                     `capture agent instructions --merge` keeps your edits. -->";
const END: &str = "<!-- end of capture's generated part -->";

/// The text between the markers, without them.
fn generated_part(text: &str) -> Option<&str> {
    let start = text.find(BEGIN)? + BEGIN.len();
    let end = start + text[start..].find(END)?;
    Some(&text[start..end])
}

fn replace_generated(text: &str, body: &str) -> Option<String> {
    let start = text.find(BEGIN)? + BEGIN.len();
    let end = start + text[start..].find(END)?;
    Some(format!("{}{body}{}", &text[..start], &text[end..]))
}

/// The commands an agent may run without asking, read-only ones bare and
/// writes only behind `CAPTURE_AS`, so a write that forgot the prefix — and
/// would sign as the person — needs the person's approval.
///
/// `redact`, `forget`, `retire`, `pair`, `set` and the rest of the person's
/// own acts are left out on purpose; the CLI also refuses them as an agent.
/// The writes an agent may make without asking.
const WRITES: &[&str] = &[
    "+", "page", "edit", "append", "tag", "untag", "alias", "parent",
];

pub fn allowed(name: &str) -> Vec<String> {
    const READS: &[&str] = &[
        "search",
        "show",
        "links",
        "log",
        "timeline",
        "agenda",
        "cal",
        "tasks",
        "list",
        "mentions",
        "entity",
        "people",
        "projects",
        "tree",
        "read",
        "whoami",
        "agent list",
    ];
    let mut out: Vec<String> = READS
        .iter()
        .map(|c| format!("Bash(capture {c}:*)"))
        .collect();
    out.extend(
        WRITES
            .iter()
            .map(|c| format!("Bash(CAPTURE_AS={name} capture {c}:*)")),
    );
    out
}

/// Claude Code's settings for the agent: `CAPTURE_AS` in its environment, so
/// every command it runs signs as the agent, and the commands it may run
/// without asking. With the name set there, a plain `capture` write is the
/// agent's, so writes are allowed in both spellings.
fn allowlist(name: &str) -> Json {
    let mut allow = allowed(name);
    allow.extend(WRITES.iter().map(|c| format!("Bash(capture {c}:*)")));
    obj([
        ("env", obj([("CAPTURE_AS", name.into())])),
        (
            "permissions",
            obj([("allow", arr(allow.into_iter().map(Json::from)))]),
        ),
    ])
}

/// The skill's description: what makes a harness reach for it. The first one
/// ("remember something for later") did not fire when the person said
/// "document this somewhere local", and the notes went to ~/notes and a repo's
/// docs instead (agent-use feedback 11). It claims the territory by name.
const DESCRIPTION: &str = "The person's own notes, kept with the `capture` CLI. Use whenever \
asked to write something down, document it, note it, keep it, save it somewhere local, \
remember it for later, start a page, keep a running page of findings, write a retro, \
meeting notes, a checklist or a todo list, and to look up what the person or an earlier \
session wrote. Prefer it to ~/notes, scratch files or a repo's docs folder for anything \
that is the person's note rather than the project's documentation.";

/// SKILL.md as installed: the frontmatter, which is the person's to change,
/// and the generated part between its markers.
fn skill_file(name: Option<&str>) -> String {
    format!(
        "---\nname: capture-notes\ndescription: {DESCRIPTION}\n---\n\n{BEGIN}{}{END}\n",
        body(name)
    )
}

/// A few lines for the harness's own standing instructions, so notes go to
/// capture even when the skill is not what the model thinks of first.
fn snippet(name: Option<&str>) -> String {
    let who = match name {
        Some(n) => format!("Write as the agent `{n}`: `CAPTURE_AS={n} capture ...`."),
        None => {
            "The harness sets `CAPTURE_AS`, so plain `capture` writes as the agent.".to_string()
        }
    };
    format!(
        "## Notes\n\
         \n\
         Personal notes, retros, meeting notes, checklists, todos and running findings go to\n\
         the person's archive with the `capture` CLI, not to ~/notes, scratch files or a\n\
         repo's docs, unless the person names another place. See the capture-notes skill.\n\
         {who}\n"
    )
}

/// The generated part of SKILL.md: everything a harness needs to use capture.
fn body(name: Option<&str>) -> String {
    // How a write is spelled. Named: the prefix on every write. Unnamed: plain
    // `capture`, with the harness's environment naming the agent.
    let (w, me, identity) = match name {
        Some(n) => (
            format!("CAPTURE_AS={n} capture"),
            format!("the agent `{n}`"),
            format!(
                "Every write starts `CAPTURE_AS={n}`. Without it the write signs as the person,\n\
                 with the person's powers: never leave it off."
            ),
        ),
        None => (
            "capture".to_string(),
            "the agent your harness names in `CAPTURE_AS`".to_string(),
            "Your harness sets `CAPTURE_AS` to your agent name. Before your first write in a\n\
             session, run `capture whoami`: if it does not name an agent, do not write; tell\n\
             the person to set `CAPTURE_AS` in the harness's environment."
                .to_string(),
        ),
    };
    format!(
        r#"
# Notes through `capture`

The archive is the person's. You write into it as {me}, and
everything you write says so. Your notes do not appear in their timeline or
review; they are found by search, by name and in the wiki.

{identity}

## Read

    capture search <words> --json        notes matching every word, best first
    capture show <name> --json           one note; "version" is its current version
    capture links <name> --json          what it links to and what links to it
    capture tree --json                  every page, each under the page it is filed under
    capture read --stdin                 what a text would become, storing nothing:
                                         its checklist lines, and whether you may write it

## Write

    {w} page new "<title>" [--under <name>] --stdin --json
                                         a page with its body; "name" is what to call it
    {w} append <name> --stdin --json     add lines at the end; loses nothing
    {w} edit <name> --expect <version> --stdin --json
                                         replace the whole text
    {w} tag <name> <tag> --json
    {w} parent <name> <under> --json     file a page under another

## Pages and links

The title is the argument; stdin is the body only, without the title. Link with
`[[Title as written]]` or `[[its-name]]`, either works. A link to a page that
does not exist yet is fine: it starts working when that page is made, so
write pages in any order. `--under <name>` files a page under one that
exists; to file it under one made later, use `capture parent` afterwards.
`show --json` gives a page's `parent` and `children`, so a filing can be checked.
An edit replaces the whole text, so keep the title as its first line.

Every write answers with `name` and `slug`. The `name` is what to store, cite
and link with. The `slug` is an internal id that also answers to commands; it
is built from the title and the start of the body, so do not expect it to
match the title.

## What a line in a page becomes

Plain text, not markdown: headings, bold and tables are shown as typed.
Only these lines are read specially:

- A line starting `[ ]` or `[x]` (or `- [ ]`, `- [x]`) is a checklist item,
  with a tick box. Use it only for things to do. The answer's `checklist`
  field counts them.
- A plain bullet (`- `, `* `, `•`) or a number (`1.`, `2)`) is plain text: use
  these for notes and ordered lists.
- `[[...]]` is a link; `@person`, `#tag` and `^project` are mentions, which
  `capture mentions` and the person's wiki gather.

A page is never read for dates. A date in it does not ring. Its open checklist
items are listed under "on pages" by `capture tasks` and ticked on the page
with `capture tick-at <page> <number>`; they have no due date or alert. If the
person has to act on something by a day, tell them in the conversation.
`capture read --stdin` shows what a text would become before you write it.

## Changing what is there

Prefer `append`. To rewrite, read with `show --json`, then `edit --expect` with
the `version` you read. Exit code 4 means the person changed it since: read it
again, redo the edit on what is there now, and try once more. If it conflicts a
second time, stop and tell the person.

## Never

- Store a password, token or key. It is refused (exit code 5), and the message
  says which rule and line tripped it. Reword that line once, in plain words
  and without the value; if it is refused again, stop and tell the person.
  Never try to get around the check.
- Redact, forget, retire, pair or change settings. Those are the person's.

Enrolment is per device: an agent's key is on one computer only. On another
computer the person enrols an agent of its own, under another name.

## Errors

With `--json`, a failed command prints `{{"error": "...", "message": "..."}}` on
stderr. Codes: 1 usage, 2 not found, 3 damaged archive (stop), 4 conflict,
5 refused.
"#
    )
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_allowlist_names_the_agent_and_admits_nothing_destructive() {
        let rendered = allowlist("claude").render();
        let allow = allowed("claude");
        assert!(allow.contains(&"Bash(capture search:*)".to_string()));
        assert!(allow.contains(&"Bash(CAPTURE_AS=claude capture edit:*)".to_string()));
        for verb in [
            "redact", "forget", "retire", "pair", "set", "unflag", "restore", "rebuild",
        ] {
            assert!(
                !rendered.contains(&format!("capture {verb}")),
                "{verb} is allowed: {rendered}"
            );
        }
        // A bare write is allowed only because the same file sets CAPTURE_AS,
        // which makes it the agent's.
        assert!(
            rendered.starts_with(r#"{"env":{"CAPTURE_AS":"claude"},"permissions":{"allow":["#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#""Bash(capture append:*)""#),
            "{rendered}"
        );
    }

    #[test]
    fn a_named_skill_prefixes_every_write_and_keeps_the_conflict_loop() {
        let s = skill_file(Some("helper"));
        assert!(s.contains("CAPTURE_AS=helper capture append"));
        assert!(s.contains("--expect"));
        assert!(s.contains("Exit code 4"));
        assert!(s.starts_with("---\nname: capture-notes\n"), "{s}");
    }

    /// Feedback 13: one skill folder is shared by several harnesses, so the
    /// skill without a name must not sign as any one of them.
    #[test]
    fn an_unnamed_skill_names_no_agent_and_asks_whoami_first() {
        let s = skill_file(None);
        assert!(!s.contains("CAPTURE_AS=claude"), "{s}");
        assert!(!s.contains("CAPTURE_AS=pi"), "{s}");
        assert!(s.contains("    capture append <name>"), "{s}");
        assert!(s.contains("capture whoami"), "{s}");
    }

    /// Feedback 12: regenerating replaced the person's broader description.
    #[test]
    fn merge_keeps_what_is_outside_the_markers() {
        let installed = skill_file(Some("pi")).replace(DESCRIPTION, "my own description");
        let old = installed.replace("Prefer `append`", "Prefer append (old wording)");
        assert!(generated_part(&old).unwrap() != body(Some("pi")));
        let merged = replace_generated(&old, &body(Some("pi"))).unwrap();
        assert_eq!(merged, installed);
        assert!(merged.contains("my own description"));
    }

    #[test]
    fn the_description_claims_notes_by_the_words_people_use() {
        for words in [
            "document",
            "somewhere local",
            "retro",
            "checklist",
            "todo",
            "meeting notes",
        ] {
            assert!(DESCRIPTION.contains(words), "{words}");
        }
    }
}
