## ADDED Requirements

### Requirement: An agent writes as its own origin

An agent SHALL be enrolled as a separate origin with role `agent`. Writes made
on its behalf SHALL be signed by that origin, and its history SHALL name it.

#### Scenario: An agent's edit is attributed
- **WHEN** `capture agent add claude` is run and `CAPTURE_AS=claude capture page new "Build notes"` follows
- **THEN** `capture log build-notes` names `claude` as the origin of every event it wrote

#### Scenario: An agent is cut off
- **WHEN** the agent `claude` is retired
- **THEN** further writes as `claude` are refused
- **AND** events it wrote before retirement remain

### Requirement: What an agent writes is not put in front of the person

Notes whose first capture came from an agent origin SHALL NOT appear in the
timeline, review, settle or recent surfaces. They SHALL appear in search, page
lists, links and entity pages, labelled with the agent's name.

#### Scenario: Fifty pages, no backlog
- **WHEN** an agent creates fifty pages
- **THEN** the timeline and review show none of them
- **AND** a search finds them, each saying which agent wrote it

#### Scenario: An agent edits the person's page
- **WHEN** an agent appends a line to a page the person wrote
- **THEN** the page shows the new line
- **AND** its history attributes that version to the agent
- **AND** the page does not move in any list

### Requirement: An agent cannot store a credential

A write from an agent origin whose text holds a credential SHALL be refused
and nothing SHALL be written. The check SHALL judge values (a private key block,
a password in a connection string, a value assigned to a secret-named key, a
bearer token, a known key prefix, a long random-looking string) and SHALL NOT
refuse text for its vocabulary alone. The refusal SHALL name the rule and the
line that tripped it, without repeating the value, and `capture read --stdin`
SHALL run the same check without writing.

#### Scenario: A token in agent text
- **WHEN** an agent tries to append "API key: sk-abc123def456ghi789jkl012"
- **THEN** the write is refused with a reason naming the rule and the line
- **AND** the page is unchanged

#### Scenario: Words about signing in
- **WHEN** an agent appends "check the /openid/* path redirects to the Okta login"
- **THEN** the write succeeds

#### Scenario: Checking before writing
- **WHEN** an agent runs `capture read --stdin` with text holding `DB_PASSWORD=hunter22`
- **THEN** it is told an agent would be refused, and why
- **AND** nothing is written

### Requirement: The harness setup is printed, not installed

`capture agent instructions` SHALL print a skill describing the read-then-write
loop and a permission allowlist that excludes destructive commands. It SHALL
NOT write to any harness configuration.

#### Scenario: Printing the instructions
- **WHEN** `capture agent instructions --name claude` is run
- **THEN** a skill and an allowlist are printed
- **AND** the allowlist admits `capture search` and `CAPTURE_AS=claude capture edit`
- **AND** it does not admit `capture redact`, `forget`, `retire`, `pair` or `set`
- **AND** no file outside the output is written

#### Scenario: One part at a time
- **WHEN** `capture agent instructions --skill` is run
- **THEN** only SKILL.md is printed, ready to redirect into a file
- **AND** `--snippet` prints only lines for a harness's AGENTS.md or CLAUDE.md
- **AND** `--allowlist --name <name>` prints only Claude Code settings, which set
  `CAPTURE_AS` to the agent's name in their environment

#### Scenario: A skill shared by several harnesses
- **WHEN** the instructions are printed without `--name`
- **THEN** the skill names no agent and writes with plain `capture`
- **AND** it tells the agent to run `capture whoami` before its first write and
  not to write if that does not name an agent

#### Scenario: An installed skill after an upgrade
- **WHEN** `capture agent instructions --check SKILL.md` is run on a skill whose
  generated part is from an older capture
- **THEN** it exits 4 and names `--merge`
- **AND** `--merge SKILL.md` prints the file with only the part between capture's
  markers replaced, keeping the person's own description, and writes nothing
