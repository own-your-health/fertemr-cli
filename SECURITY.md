# Security

Report a vulnerability privately through GitHub's "Report a vulnerability"
(Security tab), not in an issue.

## What fertemr touches

- Contacts no server except GitHub, for `self-update`, and the clinic's
  portal: its public `config.json` on `https://portal-<clinic>.fertemr.com`,
  then the API that file names, only when that API is on a `fertemr.com`
  host over https. Every request is one of the portal's reads, a sign-in or
  a sign-out (`docs/api.md`), sent once, never retried, with a 60-second
  limit, following only redirects that stay on https. `fertemr api` is held
  to the same reads, checked before anything is sent, and sends no download.
- Reads the user id and password once per sign-in from stdin, a named
  environment variable, or a 1Password item (`op read`, one bounded call per
  field), or not at all with `--browser`, where they are typed into the
  portal's own page. They are sent to the portal's sign-in only, and never
  stored, logged or put on a command line.
- Stores one credential per profile, the portal's session: the device id,
  the session id, the API address, the patient's ids and name and the
  sign-in time, as one vault entry. The vault (`pk_cli_auth::vault`) is
  encrypted owner-only files under `~/.config/fertemr/vault/`, with one key in
  the keychain (service `piekstra.fertemr`, account `vault-key`).
- Keeps one Chrome profile per fertemr profile for `auth login --browser`:
  `~/Library/Application Support/piekstra.fertemr/browser-profile-<storage name>`
  (under `$XDG_DATA_HOME` on Linux), owner-only (`0700`). It holds the
  portal's site storage, including its session. `--fresh-profile` signs in
  without it.
- Writes only where asked: `documents download` (owner-only `0600` files,
  never replacing one without `--overwrite`, each checked against what its
  name says it is) and `records export -o` (a stub portal on this machine
  only).
- `auth logout --profile <NAME>` signs the profile's session out at the portal
  (a portal that cannot be reached, or that answers an error other than an
  ended session, is a warning), then removes it, then its Chrome profile. One
  that another fertemr stored meanwhile is removed first and signed out after.
  Interrupted, the command can be run again for the session that was stored
  when it started. One stored meanwhile may by then be removed and not signed
  out: the portal ends it after 25 to 30 minutes idle. With Chrome open on the
  profile the session is gone and the Chrome profile stays, and the command is
  an error.
- `profiles remove <NAME>` reads the session or, with none, asks whether the
  keychain can be reached; then it removes the Chrome profile, does with the
  session as `auth logout` does, and removes the profile from the config. With
  Chrome open on it, it refuses and removes nothing. `profiles leftovers` lists what is kept under a storage name that
  no profile in the config has, and `--remove` signs it out and deletes it
  after asking.
- A keychain dialog that is denied or not answered, or a keychain out of
  reach, stops each of these with nothing signed out. Only with the vault's
  key lost, or an entry damaged, do `auth logout` and `profiles remove` go on
  without the portal being told, and say so. With the key lost, `profiles
  leftovers` stops with an error; `auth reset` is the way out.
- `auth reset` removes every session and the vault key, for every `--config`,
  since all of them share the vault. It does not contact the portals, which
  end those sessions on their own after 25 to 30 minutes idle.
- Every command that uses a sign-in must name its profile with `--profile`.
  No variable, setting or default stands in for it.
- The config file holds the profile names and each one's portal, clinic name
  and label. The first storage name written to it leaves a copy of the file as
  it was beside it, `config.json.before-storage-names` (owner-only), for going
  back to a release before.
- A keychain dialog nobody answers: at a terminal the command waits for it;
  without one, it ends after 60 seconds with exit 3 (`key_not_read`), and
  `FERTEMR_KEYCHAIN_WAIT` sets another wait.

## What fertemr never does

- Writes to the portal: no message is sent or marked read, no form saved, no
  terms accepted.
- Sends a record or its contents anywhere but stdout or a file you name.
