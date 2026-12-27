---
status: proposed
date: 2026-12-21
superseded-by:
---

# ADR 0112: MCP agents reach every shared org through one endpoint

Proposed to replace the MCP line of ADR 0041 ("MCP agents ... stay with the home org").

## Context

ADR 0041 loads guest orgs side by side, each with its own cache and engine. The MCP server kept reading only the home org's cache, so a guest org's chats did not exist for agents, and it used the engine of whichever org connected first: when a guest org connected first, home-org writes, images, calendar and transcripts went through the guest session. People who work in a guest org want their agents there too.

Options were an endpoint per org (its own port or path) or the org as part of the MCP model on the one endpoint. An endpoint per org needs a config entry per org in every agent CLI and a port per org, which already clashes for accounts (ADR 0030), and an agent could not follow two orgs in one session.

## Decision

- One endpoint and one port. Every tool acts on the home org unless it gets `org`: a tenant id or an org name, case-insensitive. A name that two shared orgs carry asks for the id. The default is always the home org, not the org the window shows.
- `list_orgs` lists the home org and the guest orgs shared with agents: id, name, whether the org is loaded in this run, and what agents may do there. `list_chats`, `list_channels`, `recent_messages`, `search_messages` and `read_messages` name the org they read; they list one org, never a merge. Events of a guest org carry `org`.
- Permissions per org: access, chats, channels, write, review, calendar, transcripts, meetings. MCP on or off and the port stay global. A write window belongs to one org's chat. They are app settings in the home cache (ADR 0041): the home org's on `mcp.settings` as before, the guest orgs' on `mcp.org_settings` by tenant id. A guest org starts with no access.
- An unknown org and an org the user did not share get the same answer. A shared org that is not open in this run asks the user to open it once. A conversation id of another org without `org` is plain not found and names only the org that was searched.
- Each org's own engine does its work: reading images, refreshing, writes, reactions, edits, deletes and transcripts. Proposals, reaction proposals, revisions, write windows, live captions and unseen results keep their org and are looked up by org and chat id together, because chat ids repeat across orgs (`48:notes` is in every org). A write without review goes out through that org's engine; a draft under review shows in that org's conversation and is sent from there, and the activity list switches to that org to open it.
- Calendar, availability and new meetings stay with the home org: a guest org has no calendar (ADR 0017). Calendar details (ADR 0083) have no switch there either.
- File attachments (ADR 0071) stay with the home org: a draft with files is queued in the same transaction as its outbox row, and that outbox is the home org's. `write_message` refuses files for a guest org.
- What came after this work started (the `teams` command, calls, files read with `get_file` through the command, presence, follow-ups, drafts for a new chat, chat list changes) stays with the home org.
- `events/poll` only reports the home org. It checks each event against the home org's cache, so a guest org's events are left out; `wait_for_event` reports them.

## Consequences

- Agents that never pass `org` see and do what they did before.
- rusty-teams loads every shared guest org at start, and an org when the user shares it, without showing it: a full sync and an engine per shared org, as if the user had opened it. Unshared orgs keep the light watch. A shared org whose sign-in is refused is left unloaded without a sign-in window or a notice, until the user opens it. Turning sharing off leaves a loaded org loaded until the app quits.
- MCP on is also the home org's access switch: turning MCP on for a guest org's chat (starting an agent run there) shares the home org with what it shared before.
- Migration 0058 adds `org` to the two proposal tables; rows from before belong to the home org.
- Agent runs started from a guest org's chat name the org in their prompt.
- A write without review whose org closes before it goes out waits for review instead.
