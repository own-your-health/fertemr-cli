# fertemr

Unofficial; not affiliated with or endorsed by Redshift Technologies or any
clinic.

`fertemr` is for anyone whose fertility clinic runs its patient portal on
the FERT fertility EMR, at `portal-<clinic>.fertemr.com`. It signs in to the
portal as you, with your own portal user id and password, and reads your
records: lab results, visits, embryology records, the files the clinic
shared, messages and their attachments, intake forms and the treatment
calendar. It writes them as FHIR (`records-stream/v1`), which
[medrec](https://github.com/own-your-health/medrec-cli) files
(`medrec import --from fertemr`) and any other reader of the stream can use.
It is read-only: it sends the portal's own list, get and download reads, and
nothing that changes anything there.

FERT publishes no patient API and has no developer program for patients, so
there is nothing to register. fertemr reads the API the portal's own web app
calls, as the patient, with the patient's sign-in. `docs/api.md` records how
that was decided and every call fertemr makes.

## The portal's terms

The portal publishes no terms on automated access. Its sign-in answers carry
the terms it wants accepted. When they say new terms are waiting, fertemr
says so and stops, and you accept them in the portal yourself; fertemr never
accepts them. fertemr reads only your own records, one request at a time,
and changes nothing in the portal.

## Install

```sh
cargo install --git https://github.com/own-your-health/fertemr-cli --locked
# or download a release: fertemr-<target>.tar.gz, then `fertemr self-update` later
```

## Quick start

```sh
fertemr profiles add me
fertemr orgs show <clinic>       # the clinic's public config.json; no sign-in
printf '%s\n' '<portal user id>' "$PASSWORD" | fertemr auth login --profile me --portal <clinic> --stdin
fertemr records export --profile me --ndjson | tail -1    # the trailer: what was read

# File the records with medrec (it runs the export itself):
medrec config set providers fertemr
medrec import --from fertemr --from-profile me --patient <ID> --profile <records folder>
```

`<clinic>` is the short name in the portal's address (`someclinic` for
`portal-someclinic.fertemr.com`). `<ID>` is the patient id `fertemr patients
list --profile me` prints. A 1Password item works in place of stdin:
`--op-item op://<VAULT>/<ITEM>` reads its `username` and `password` fields.

## What needs you

| Step | When | What you do |
| --- | --- | --- |
| A 1Password approval | each sign-in with `--op-item` | approve the two reads (username, password) |
| The macOS Keychain | the first run of a new or upgraded binary | allow it to read fertemr's one vault key ("Always Allow") |
| New portal terms | a sign-in the portal answers with terms waiting | accept them in the portal, then sign in again |

The portal asks for no texted or emailed code, so a sign-in needs nothing
else from you.

## How long a sign-in lasts

The portal ends a session after 25 to 30 minutes idle, and sets no fixed age
shorter than 8.5 hours (`docs/api.md`). fertemr keeps no password to renew it, so a pull usually
starts with a sign-in, and an export right after it. When the session has
ended, every command that reads the portal is exit 3 and names the sign-in
to run. `fertemr auth status --profile <NAME> --check` asks the portal
whether it still takes the session, and counts as use: run every 20 minutes,
it keeps a session alive.

## Use

One profile per portal account:

```sh
fertemr profiles add me
fertemr orgs show someclinic                    # the clinic's public config.json; no sign-in
fertemr auth login --profile me --portal someclinic --op-item "op://VAULT/ITEM"
fertemr auth status --profile me --check    # one read: does the portal still accept the session?
fertemr patients list --profile me
fertemr documents list --profile me
fertemr documents download --all --profile me -o ~/Archive/Clinic
fertemr records export --profile me --ndjson | head -1    # the stream's header

# medrec runs the export itself:
medrec config set providers fertemr
medrec import --from fertemr --from-profile me --patient <id> --profile <records folder>

# One read of the portal's API, printed as the JSON it answers (docs/api.md lists them):
fertemr api PPVisits/List --profile me
```

`--portal` takes the clinic's short name (`someclinic` for
`portal-someclinic.fertemr.com`), its host or its URL. fertemr reads the
portal's public `config.json` for the clinic's name and its API address,
and signs in only to an API on `fertemr.com` over https.

Every command that uses a sign-in takes `--profile <NAME>`. No variable,
default or lone profile stands in for it: without it, or with a profile that
is not configured, the command is exit 2 and lists the configured profiles,
before the keychain is read or a request made. `profiles`, `orgs`, `auth
key`, `auth reset`, `info`, `self-update` and `completions` refuse `--profile`
(exit 2).

`fertemr profiles rename <FROM> <TO>` keeps the profile signed in. A profile
removed and added again starts signed out. `fertemr profiles leftovers` lists
the sessions and browser profiles that no profile in the config has, and
`--remove <STORAGE_NAME>` signs its sessions out at the portal and deletes it,
after asking or with `--force`. Another `--config` of yours may still use a
listed one, and would be signed out too.

Every command takes `--json` and prints one schema-tagged document, except
`records export --ndjson`, whose NDJSON stream is the output (`--json` with
it is exit 2).

| Command | Output schema |
| --- | --- |
| `patients list` | `patient-list/v1` |
| `records export` | `records-stream/v1` (NDJSON) |
| `documents list` / `download` | `document-list/v1` / `document-download/v1`, `document-download-batch/v1` |
| `orgs list` / `show` | `org-list/v1` |
| `api` | `api-response/v1`: the envelope's data, as the portal answers it |
| `auth login` / `status` / `logout` | `auth-login/v1` / `auth-status/v1` / `auth-logout/v1` |
| `auth reset [--force]` | `auth-reset/v1`, the family's: `entries_removed`, and `sessions_removed`, the same count, deprecated: it goes at the next minor version; `ended_at_provider: false`, since no portal is told; `remedy`, the command that signs in again. No profile |
| `auth key [--no-dialog\|--wait <SECONDS>]` | `auth-key/v1`: reads the vault's key past every cache and says whether macOS asked. No profile. Run it once at the screen after an install or an update and choose Always Allow |
| `profiles list` | `profile-list/v1` |
| `profiles add` / `rename` / `remove` | `profile-change/v1` |
| `profiles leftovers` / `--remove` | `profile-leftovers/v1` / `profile-leftover-removed/v1` |
| `info` | `cli-info/v1`: profiles `health-records/v1` and `documents/v1`, capabilities `login-profiles` and `auth-status-check` |

| Exit code | When |
| --- | --- |
| 0 | ok |
| 1 | other errors. From the keychain: the vault's key is lost (`fertemr auth reset`), a stored session does not read (`fertemr auth logout`), or the read failed with a general keychain error, which a click on Deny can be. Also the vault's key not given at a terminal: its dialog was denied there, or the keychain is locked; nothing is lost, so run the command again and allow it. While the dialog is open the command waits |
| 2 | usage |
| 3, sign in again | not signed in, or the portal ended the session. `error.remedy` has the command |
| 3, allow the keychain's dialog and run again | `error.reason` `key_not_read`; the session is kept and nothing is lost. The keychain refused the read, or nobody answered its dialog: a read without a terminal waits 60 seconds for it (`FERTEMR_KEYCHAIN_WAIT` sets another wait in seconds, `0` for none; do not run it again at once, since each run raises another dialog: answer it, or run `fertemr auth key` at the screen). Also `profiles leftovers` with `--no-dialog` or `--wait`, and `auth key` whenever the key was not given (a denied dialog, `--no-dialog` when one is needed, `--wait` ran out); a lost key is exit 1 from `auth key` too |
| 4 | not found: a portal with no `config.json`, a document id the portal does not list |
| 5 | the portal failed or its answer could not be read; the keychain is out of reach; or another fertemr held the session lock for too long. After that last one, `auth logout` and `profiles remove` have deleted the session and signed it out: run the same command again to finish |
| 6 | a destructive command (`auth reset`, `profiles remove`, `profiles leftovers --remove`) without a terminal to ask on and without `--force` |

A key that was not given has `error.reason` `key_not_read`, whatever the exit
code: exit 1 at a terminal, exit 3 without one past its wait, and exit 3 from
`auth key` always (cli-common's `auth key` contract, DESIGN.md §1.4). A script
that must tell "allow the keychain's dialog" from "sign in again" reads
`error.reason`.

`records export --ndjson` that fails before its stream begins prints the error
line, then its `--json` error document as the last line of stderr, so medrec
reads why; stdout stays empty. `--ndjson` with `--json` is refused (exit 2),
with its document on stdout as `--json` asks, since no stream begins.

## Signing in

The user id and password are sent once, to the portal's sign-in, and never
stored. Only the session the portal answers is kept. They come from one of:

| Flag | Where they come from |
| --- | --- |
| `--op-item op://VAULT/ITEM` | the 1Password item's `username` and `password` fields, one `op read` each (1Password may ask to approve) |
| `--stdin` | two lines on stdin: the user id, then the password |
| `--from-env VAR` | the same two lines in an environment variable |
| `--browser` | the portal's own sign-in page, in a Chrome window fertemr opens; fertemr reads the session from the page once you are signed in |

They are never taken on the command line. A refused sign-in is exit 3,
sent once and never retried. With a session already stored for the
profile, `auth login` is exit 2 unless `--overwrite`. A later sign-in reuses
the profile's portal and its device id, so `--portal` is needed only the
first time.

The portal ends a session on its own, after 25 to 30 minutes idle
(`docs/api.md`), and fertemr keeps no password to renew it, so a pull
usually starts with a sign-in. When the session has ended, every reading
command is exit 3 naming the sign-in that starts a new one (`auth login
--profile <NAME> --overwrite`).

| What | Where | Removed by |
| --- | --- | --- |
| The session: the portal, its API address, the device id, the session id, the patient's ids and name, the sign-in time; one entry `<storage name>/<portal>/<label>` | fertemr's vault: one encrypted, owner-only (`0600`) file per entry under `~/.config/fertemr/vault/`, sealed with one key, the keychain item `vault-key` in service `piekstra.fertemr` | `fertemr auth logout --profile <NAME>`, or `fertemr profiles remove <NAME>`, which also sign out at the portal; `fertemr auth reset` removes every entry and the key without telling it |
| The Chrome profile `--browser` signs in through, one per profile | `~/Library/Application Support/piekstra.fertemr/browser-profile-<storage name>`, owner-only (`0700`); under `$XDG_DATA_HOME` on Linux | `fertemr auth logout --profile <NAME>`, after the session; `fertemr profiles remove <NAME>`, before it |
| The profile's portal, clinic name and label | fertemr's config file | `fertemr profiles remove <NAME>`, after its session and browser profile |

The vault is one per Mac or Linux account, whatever `--config` says: `fertemr
auth reset` removes the sessions of every config. It is for a lost or damaged
key, and asks first, or takes `--force`. `auth logout` and `profiles remove`
work without the key, but then cannot tell the portal, and say so.

A profile's storage name is the name it was added with; a profile added by
v0.2.0 or later has 16 random hex digits after it. A rename does not change
it.

## Upgrading to v0.4.0

Nothing to do for sessions. Scripts change where they relied on one of these:

- `auth-reset/v1` counts what went as `entries_removed`, with
  `ended_at_provider: false` and a `remedy`. `sessions_removed`, the same count,
  is still there and deprecated: it goes at the next minor version.
- `auth reset`'s line on stderr without `--json` ends with the remedy as well:
  "sign in again:" and `fertemr auth login --browser --profile <NAME>`. A script
  that matched the whole line reads `--json` instead.
- A command that nobody watches no longer waits for ever for the keychain:
  without a terminal it ends after 60 seconds with exit 3 (`key_not_read`).
  `FERTEMR_KEYCHAIN_WAIT` sets another wait in seconds, `0` for none. At a
  terminal nothing changes.
- A missing, unknown or malformed `--profile` has a reason in the JSON error:
  `profile_required`, `profile_unknown`, `profile_invalid`. Exit 2, as before.
- `records export --ndjson` without `--json` that fails before its stream begins
  ends stderr with its error document.
- New: `auth key`.

Going back to v0.3.0 needs nothing: the config and the vault are as v0.3.0 left
them.

## Upgrading to v0.3.0

Nothing to do for sessions. Scripts change where they relied on one of these:

- A keychain that did not give the vault's key has `error.reason`
  `key_not_read`: exit 1 for a denied dialog, exit 3 for a refusal or a dialog
  nobody answered. A lost key is `vault_key_unusable`, a keychain out of reach
  `keychain_unreachable` (exit 5). `credential_unreadable` is only a stored
  session that is damaged.
- `profiles remove` of a profile with no session, with the keychain out of
  reach, changes nothing (exit 5). It removed the browser profile and the
  profile.

Going back to v0.2.1 works.

## Upgrading from v0.1.x

Nothing to do for sign-ins: the profiles you have keep their names, sessions
and browser profiles. Scripts may need these changes:

- `FERTEMR_PROFILE` is not read: pass `--profile <NAME>` on each command.
- `profiles add` of a configured profile is exit 2 (it was 0). A setup step
  that may run twice checks `profiles list --json` first, and adds only a
  name that is not in it.
- `profiles remove` of an unknown profile is exit 2 with `--force` or at a
  terminal (it was 4). From a script without `--force` it is exit 6.
- `profiles remove` signs out at the portal, as `auth logout` does.
- `profiles add` and `profiles remove` print `profile-change/v1`, with
  `action` and `name`. `profile-add/v1` and `profile-remove/v1`, with their
  `profile`, `added`, `session_removed` and `browser_profile_removed`, are
  gone.

Going back to v0.1.2 works as long as no profile was added or renamed since
the upgrade. After that v0.1.2 refuses the config (exit 1, "was written by a
newer version") and changes nothing. Before you install it, remove each
profile added since and rename each renamed one back, with this release; or
put back a copy of the config made before the first such change.

## What the export carries

| Portal | FHIR |
| --- | --- |
| The signed-in patient | `Patient` |
| Visits | `Encounter`, `finished` once past, `planned` before |
| Lab results | one `Observation` per result, the value spelled as the portal spells it (`1.50` stays `1.50`; `<0.10` is a comparator); one `DiagnosticReport` per order, with its report PDF as `presentedForm` and a `Binary` |
| Embryology records | one `Observation` per embryo, with stage, grade and the freeze, transfer or discard dates as components |
| Files the clinic shared | `DocumentReference` and `Binary`; an external link is a `DocumentReference` with its URL |
| Messages in the Inbox, Sent and Archive folders | `Communication`, a reply naming the message it answers; each attachment a `DocumentReference` and `Binary`. Drafts and trashed messages stay out |
| Intake forms | `QuestionnaireResponse`, the answers under their sections |
| The treatment calendar | one `DocumentReference` and `Binary` holding the portal's JSON |

Every resource carries `meta.source` `fertemr:portal`, a stable id, and a
tag saying it was mapped from the portal. A `Binary` follows the resource
that names it. What the portal does not serve the patient (a list not
offered, a list that fails, a file that is not the PDF it claims to be) is a skip in
the stream's trailer with its code, not an error. A session that ends
mid-export ends the stream incomplete (`complete: false`, exit 3), and medrec
files nothing from it.

`--since D` leaves out what is dated before D. Files, embryology records
and the patient carry no date of their own and are always included; the
header lists them in `since_unbounded`.

`-o DIR` writes the stream to `DIR/records.ndjson` instead (`0600`, under a
temporary name renamed into place). It is for a stub portal on this machine
only: against a real portal it is exit 2, and real records go straight into
medrec.

## Development

`make verify` runs fmt-check, clippy, the tests and the smoke test. The
tests are offline: a stub portal on 127.0.0.1 answers from synthetic
fixtures (`tests/fixtures/README.md`), and sessions live in an in-memory
vault. See `AGENTS.md` and `CONTRIBUTING.md`.

To try fertemr by hand on synthetic data, run the same stub as a process and
point fertemr at a scratch vault:

```sh
cargo run --example stub-portal        # prints its address, user id and password
export XDG_CONFIG_HOME=$(mktemp -d) FERTEMR_KEYCHAIN_SERVICE=piekstra.fertemr.stub
fertemr profiles add test
printf '%s\n' user@example.com right-password | fertemr auth login --profile test --portal <address> --stdin
```

`STUB_SCENARIO` (`no-forms`, `visits-fail`, `bad-pdf`, `no-calendar`,
`logout-fails`, `expire-after=N`) makes it answer the way the tests' cases do.

## License

Copyright (C) 2026 Caleb Piekstra. Licensed under the GNU Affero General
Public License, version 3 only (AGPL-3.0-only); see LICENSE. Releases up to
and including v0.1.2 were published under MIT OR Apache-2.0.
