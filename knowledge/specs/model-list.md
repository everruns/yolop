---
type: Product Specification
title: Model list
description: Defines the model list contract for Yolop, the ordered cross-provider menu of models a session offers and switches between.
---

# Model list

Status: v1 implemented.

## Why

Providers publish hundreds of models. Yolop used to answer "which model?" with a
catalog: `/model` showed one provider's entire models API response, and ACP was
offered every discovered model of every credentialed provider. A user switches
between a handful, and none of the surfaces knew which handful.

The model list is that handful, made explicit. It is the menu, not a decoration
on top of one: the pickers and ACP serve *it*, and browsing a provider's full
catalog is the path behind it rather than the default view.

It is deliberately not called favourites or bookmarks. Those words describe
marking items in a larger list you still browse; here the list *is* the offer,
and the catalog is the exception.

## What

### One ordered, cross-provider list

An entry names a provider **and** a model, plus an optional reasoning effort and
display label. The pairing is the point: the same weights reached through a
direct account and through OpenRouter are different entries, and selecting one
switches provider and model together. Order is the user's and is preserved
everywhere the list is shown.

Stored as `[[models]]` in `settings.toml` (`crate::config::model_list`):

```toml
[[models]]
provider = "openai"
model = "gpt-6.2-sol"
effort = "high"
```

An unset list means "never configured" and resolves to a built-in default menu
led by `openai/gpt-6.2-sol`. The first edit materializes that default and
appends to it, so a user never silently loses the entries they were using.
Loading is tolerant like the rest of settings: an entry naming an unsupported
provider or missing a model is skipped, never fatal.

A profile may carry its own `[[models]]`, which replaces the global menu rather
than merging into it: a profile that names a menu means "these models, for this
job".

### Surfaces

| Surface | Behavior |
|---|---|
| `/model`, status-bar click | Opens the list. A trailing "Browse all models…" row falls through to the provider picker and that provider's catalog. |
| `/model <id>` | Applies the entry directly when the id is on the list; otherwise the pre-list per-provider picker, as before. |
| ACP `configOptions` | The `model` select option serves the list, filtered to entries whose provider is usable, plus the model in use. |
| `yolop config models …` | Shows and edits the list: bare `models` or `list`, plus `add`, `rm`, `move`, `reset`, catalog `search`, and a model `test`. |

Credential filtering differs by surface on purpose. ACP hides entries whose
provider has no credential, because an editor cannot run a login wizard and an
unusable option is a dead end there. The TUI picker and both catalog-list forms,
`yolop config models` and `yolop config models list`, show them marked instead:
picking a model you have not signed in to yet is a
legitimate way to start using it, and hiding rows from the command that edits
them is how a user loses track of their own list.

### Selecting an unauthenticated model authenticates

Picking a listed model whose provider has no credential is a request to use that
model, so the TUI treats sign-in as part of the same gesture: it opens the
provider's existing credential step, holds the picked entry, and applies it once
authentication succeeds. Every credential path (token paste, environment,
Codex and OpenRouter browser login, custom endpoint) funnels through one hop for
this, so authentication lands on the model the user picked rather than dropping
them in a catalog.

### Local management

The TUI and ACP expose `/model list|add|remove|move|search|test` through the
same menu operations as the CLI and loopback form. No working model is
required. Only an explicit test sends a potentially paid inference request.
The terminal provider field opens setup. Browsing another provider leaves
the live model alone until confirmation. A model missing from an authoritative
catalog fails selection and leaves the previous selection intact.

After setup or logout, the first command and turn must work with the new
selection even if the session's original provider lacks credentials. Retain
only the registered driver identity for engine validation. Never preserve
an old token or endpoint to keep the session usable.

### CLI administration

`yolop config` is a `CliCapability` available both detached and through the
attached control plane. This lets the agent edit configuration on request without
schemas costing prompt budget every turn. `models list` and catalog `search` are read-only; list mutations and the
chargeable model `test` are consequential. `config model show|set|clear` reads and
writes the persistent default model in either mode. Live session switching stays
with `/model`, `/setup`, and the runtime model controls.

Every list mutation reads the resolved list, changes it, and writes the whole thing
back, so ordering is explicit and there is one write path. The capability does
not expose a second agent-tool editor.

A model reference resolves as `provider/model`, `provider:model`, or a bare
model id when it names exactly one entry. Ambiguity is an error naming the
candidate providers, never a guess: distinguishing one model across two
providers is what the list is for.

### Discovery, smoke testing, and explicit selection

`config models search <query> [--provider <name>]` searches the existing provider
catalog by id or display name, case-insensitively. With no provider it uses the
configured provider or environment selection. Results show separate provider
and model arguments usable with `config models add`, plus name and advertised
context length. Result count and encoded bytes are bounded for the attached
control channel; a truncated result reports the total and asks for a narrower
query. Unsupported catalogs and failed discovery return actionable
errors; suggestions are not presented as discovered models.

`config models test <reference>` sends one short prompt through the normal chat
driver, without tools, session history, or menu writes. It accepts a listed
reference or label, or an unlisted `provider/model` target, applies pinned
reasoning effort, and reports success and elapsed milliseconds. Provider errors,
incomplete or empty responses, and a bounded timeout fail with nonzero CLI
status. The call is chargeable and retains response-size and wall-clock limits.

Explicit `-m` selection shares reference resolution with the smoke test. A
recognized provider prefix selects that provider; gateway model ids whose first
segment is also a provider name must include their gateway prefix, for example
`openrouter/openai/gpt-6.2-sol`. Bare provider-relative specs remain accepted.
Ambiguous listed ids and malformed specs fail locally. Interactive startup
and provider-only switches never query a catalog or substitute another model.
For explicit print requests and model switches, an authoritative catalog
can reject an unknown id. OpenRouter discovery is advisory. An omitted id
can still be selected and sent, and a denied turn leaves local controls usable.

### Service tiers are a setting, not entries

GPT-6.2 Sol leads the default menu and the OpenAI, Codex, and OpenRouter
suggestions. GPT-6.2 Astra is the more capable alternative; GPT-6 Luna remains
the cost-efficient choice. Saved explicit model IDs are not rewritten.
Faster tiers are not separate menu entries. OpenAI sells them as a
`service_tier` on the same model id. Available tiers belong to the upstream
profile registry, not the picker. GPT-6.2 Astra and Sol require a registry
version containing their profiles for reasoning, context, pricing and tier
metadata; a generic model ID alone is not complete model support.

So the tier is one setting, `speed` (`flex`, `default`, `fast`, `priority`,
`ultrafast`; `YOLOP_SPEED` overrides it), stamped on every user turn as
`controls.speed` (`crate::runtime::speed`). The engine drops a tier the selected
model's profile does not list, with a warning, so a global `ultrafast` is safe
across model switches and has no effect when a profile does not advertise the tier. The setting reaches providers whose driver sends `service_tier`
(`openai`); yolop's own Codex driver does not send it.

## Relationship to the per-provider default

`[default_models]` (formerly `[models]` as a table) is remembered state: the
last model chosen per provider, so a pick survives restarts and provider
switches. The list is a menu the user curates. They are different concerns and
now have different keys; a `models` *table* in an existing settings file or
profile is still read as `default_models`.

## Ownership boundary

- `crate::config::model_list` owns the entry type, defaults, and TOML parsing.
- `crate::capabilities::model_list` owns the capability, the `yolop config models` CLI,
  the credential filter (`offered_models`), and reference resolution.
- `ModelState::model_options` (ACP) and `crate::tui::setup` (the picker) are
  consumers; neither keeps its own idea of what is offered.
- Live provider/model switching stays with `SetupController::change_provider`
  (see [`conversational-control.md`](./conversational-control.md)); the list
  calls it rather than reimplementing it.
- Provider catalog discovery stays with `crate::capabilities::model_discovery`.

## Related

- [`configuration.md`](./configuration.md), the settings file and its schema.
- [`conversational-control.md`](./conversational-control.md), the contract every
  control surface inherits, including the attached-CLI exception.
- [`acp.md`](./acp.md), per-session model selection over ACP.
