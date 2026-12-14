# AGENTS.md — fertemr-cli

`fertemr` is a read-only CLI for patient portals on the FERT fertility EMR
(`portal-<clinic>.fertemr.com`). It signs in as the patient, reads the API
the portal's own web app calls, and emits FHIR for medrec, a
personal medical-records system (`records-stream/v1`, `medrec import --from
fertemr`). It conforms to piekstra-cli/1 and the `health-records/v1` and
`documents/v1` profiles, on the `pk-cli-*` crates from
[cli-common](https://github.com/piekstra/cli-common) and `pk-med-records`
from [medical-common](https://github.com/own-your-health/medical-common), which
owns the records stream, the export file and the profile's DTOs. Every
`pk-cli-*` stays on the cli-common tag medical-common pins.

## Layout

| File | Owns |
|---|---|
| `src/cli.rs` | the clap tree |
| `src/app.rs` | the commands, argument checks, output; `Env` (where sessions are kept, and whether the run is hermetic), `Host` (what `profiles` removes) and `run`, which the in-process tests call |
| `src/auth.rs` | `auth login` (stdin, environment, 1Password or browser), `status`, `logout`, `reset` (`reset_done`, `auth-reset/v1`'s shared fields); `auth key` in `src/app.rs`, which with `auth reset` refuses `--profile`; `LoginSettings`, the profile's portal, clinic and label in config |
| `src/session.rs` | `SessionStore`: a profile's session in the vault, keyed `<storage name>/<portal>/<label>`, and the refresh lock around every write; the only code that knows where it lives |
| `src/portal.rs` | the portal: `PortalAddress`, `discover` (config.json), `Api` (sign-in, reads, downloads), `check_read`, and how answers map to exit codes |
| `src/model.rs` | the portal's answers, every field optional and lenient about its JSON type |
| `src/pull.rs` | `Reader`, the documents listing and the export: every list in order, skips, `--since` |
| `src/fhir.rs` | the FHIR mapping, by hand |
| `docs/api.md` | the route decision, every call, and the traps |

## Medical data rules

These are the project's rules and are not negotiable.

- The repository carries no personal data, in code, fixtures, docs, commits,
  pull requests or issues: no names, clinics a user goes to, ids or real
  answers. Fixtures are synthetic (`tests/fixtures/README.md`);
  `tests/no_personal_data.rs` scans every tracked file and checks every
  identity field in the fixtures against its dummy value.
- Records and their contents are never sent to an outside service: no
  health-data aggregator, cloud OCR or other company's API. A Claude session
  is not one of these. A session may read records
  when the work needs it (debugging an export, mapping the portal's field
  names); real data stays out of tracked files, commits, pull requests and
  issues, and out of messages to other sessions unless they need it. A raw
  capture is deleted from `/tmp` once it has served.
- `records export -o DIR` is refused for a real portal (only a stub on this
  machine, `http://`, may write a file); real records go straight into
  medrec through a pipe.
- No FHIR, SMART or DICOM libraries, no aggregators, no one else's
  integration. The project's own crates (cli-common, medical-common) are
  not third party. General-purpose crates are fine.
- Read-only. fertemr sends only the portal's reads (`portal::READS`); a
  write would need SPEC §1.3's confirmation gate and a change to this
  paragraph in the same commit.
- No credential, session id or cookie is printed, logged or put on a command
  line. The password is never stored.

## Profiles and sessions

A profile is cli-common's (`pk_cli_config::profile`, DESIGN.md §2.5), and
`profiles` is its `ProfilesWithoutAdopt`. A command that uses a sign-in calls
`Ctx::profile` (`require_profile`) before any other work: a missing or
unknown `--profile` is exit 2, listing the configured names. Nothing else
picks one. A new command goes into the table in `tests/profile_required.rs`.

Pass the `StoredProfile` on, not its name: `storage()` is for keys, `name()`
for messages. A rename then moves nothing. Config writes go through
`ConfigStore::update`, with the request done before it.

A session is one vault entry (`pk_cli_auth::vault::Vault::for_binary`: one
keychain item, `vault-key` in `piekstra.fertemr`, and an encrypted file per
entry under `~/.config/fertemr/vault/`). It holds the device id the sign-in
sent; the portal binds the session to it, and later sign-ins of the profile
reuse it. Its name comes from the profile's settings (portal and label), so
a sign-in saves those before the session, and `auth logout` and `profiles
remove` delete it without the vault's key. A profile has one session at
most: a sign-in that would give it one under another portal or label is
refused, before it starts and again under the lock, since another sign-in of
the profile may have finished meanwhile. Every write and removal of a
session goes through `SessionStore::lock`; the lock is not re-entrant.

A removal signs the session it read out while that is still stored, so after an
interrupt it can be run again for that one. Then it takes the session the
profile has once the lock is held, and signs that out after, if it is another
(`auth::Removal`). That other one is already deleted then: an interrupt before
its sign-out leaves it live until the portal ends it idle.

A sign-in reads the vault's key first when the vault has any entry, whoever's
(`SessionStore::check_key`), so a refused or lost key stops it before anything
is sent. With an empty vault the key is read only to store the session, after
the sign-in is spent. Only `Held::Lost` may be removed unread: a keychain that
refused, did not answer or is out of reach is an error, whatever its `reason`.
A key read without a terminal ends after 60 seconds (exit 3, `key_not_read`):
stop calling the command and tell the owner, since each run raises another
dialog.

## The portal

Read `docs/api.md` before changing a call. Every call is one request, never
retried, 60 seconds at most, following only secure redirects. Errors arrive
as HTTP 500 with an envelope; `portal::Api` reads its text to tell an ended
session (exit 3) from a list not offered (exit 4) from anything else (exit
5). A list that fails during an export is a skip in the trailer; an ended
session ends the stream incomplete.

Map the portal by driving it signed in (the `browser-explore` loop) and
reading the app's own traffic. Be gentle: one request at a time, no bulk
crawling.

## Tests are offline, always

`cargo test` reads no real keychain item or browser profile, contacts
nothing beyond loopback, and reads no real record.

- `tests/common/mod.rs`: a stub portal on 127.0.0.1, answering from
  `tests/fixtures/portal/`, holding one session bound to its device id, and
  logging every request.
- `tests/e2e.rs`: every command in process (`app::run`) against the stub,
  with sessions in `Vault::new(MemoryKeys, dir)`: sign-in, export, skips,
  an ended session, documents, the passthrough's refusals, sign-out, reset,
  and what v0.1.2 wrote (`tests/fixtures/written-by-v0.1.2.json`).
  It asserts no request outside the reads is ever sent.
- `tests/cli_surface.rs`: the binary, with `FERTEMR_KEYCHAIN_SERVICE` set to
  an empty service and a per-test `XDG_CONFIG_HOME`; only paths that store no
  session: every `--help`, exit codes, the JSON error, `info`, completions,
  `NO_COLOR`, a refused sign-in against the stub.
- `tests/profile_required.rs`: medical-common's shared tests over fertemr's
  command table: each command without its profile, with any look in the vault
  or request failing the run.
- `tests/fixture_shapes.rs`: the fixtures' keys against the portal's field
  names, and the models over the fixtures.
- `tests/no_personal_data.rs`.

`examples/stub-portal.rs` runs the same stub as a process, for driving the
installed binary by hand (README § Development).

`make verify` = fmt-check, clippy, test, smoke.
