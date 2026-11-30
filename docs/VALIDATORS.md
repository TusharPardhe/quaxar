# Running a Validator

A validator is a fully synced quaxar server that signs and publishes
validations. Other servers count those validations only if they trust the
validator's key.

## Status

A quaxar validator runs on mainnet today, with public key
`n9K4MSvBALQDBWbfJDzrssXi1FTxxYdkpJDgjV91R7FyEBaAa6Rw`. quaxar is still beta
and does not claim complete parity with rippled. Run a mainnet validator only
if you accept that risk and can watch it closely.

quaxar follows rippled's consensus behaviour with two intentional
differences, both in timing only: the heartbeat runs on whole wall-clock
seconds (#183), and the establish phase ticks one interval after the local
close (#185).

## Before you start

Run the node as a non-validating server first, until it stays `full` with:

- the closed and validated ledgers advancing together, with bounded lag;
- several consecutive local closed-ledger hashes on the network's validated
  chain;
- no repeated drops from `full` back to `syncing`;
- a stable public peer endpoint, accurate host time (see
  [RUNNING.md](RUNNING.md#system-time)), enough disk, and working
  validator-list sites.

One `full` sample, or RAM filling up during initial sync, is not enough. Keep
RPC and WebSocket administration on a private interface or an SSH tunnel.

## Generate an identity

Run this once, in a private directory, ideally on an offline machine:

```bash
umask 077
quaxar validator-keys generate
```

The command creates `validator-keys.json` with mode `0600` and refuses to
overwrite an existing file. The file holds:

| Field | Content |
|-------|---------|
| `validation_public_key` | node public key (`n...`); the validator identity |
| `validation_private_key` | node private key (`p...`) |
| `validation_seed` | family seed (`s...`) |
| `validation_key` | the seed as RFC-1751 words |
| `key_type`, version, creation time | metadata (`key_type` is `secp256k1`) |

Everything except the public key is secret. Never paste the seed, private
key, words or the file into logs, issues, chat or source control.

## Configure validation

Put the seed in the service config:

```ini
[validation_seed]
<secret-family-seed>
```

Validate the config, restrict it to the service account, and restart:

```bash
quaxar --conf /etc/quaxar/quaxar.cfg config
sudo chown root:quaxar /etc/quaxar/quaxar.cfg
sudo chmod 0640 /etc/quaxar/quaxar.cfg
sudo systemctl restart quaxar.service
```

The `chown` assumes the dedicated `quaxar` account from
[RUNNING.md](RUNNING.md#systemd-service). The interactive installer instead
runs the service as the user who ran it and writes the config with mode
`0600` for that user. Check the unit's account with
`systemctl show -p User,Group quaxar.service` and keep the config readable by
that account only. Never change config or database ownership while the
service is running.

Check locally:

```bash
quaxar validator-info
quaxar server-info
```

A synced validator reports `proposing`, and `server_info` shows
`pubkey_validator`. A server without a validation key stops at `full`. Watch
the ledgers advance for a while before treating the validator as working.

## Trust and visibility

The public key is safe to publish. Other servers count its validations only if
their validator lists trust it. Explorers show a validator only after they
observe its validations, which can take several ledgers. UNL membership is
separate: a list publisher has to include the key, which normally requires an
operating history.

```bash
quaxar peers
quaxar validator-info
quaxar unl-list
quaxar rpc server_info --raw
```

If `pubkey_validator` is missing, check that the service reads the intended
config and that `[validation_seed]` holds the seed, not a public or private
key. If the server never reaches `proposing`, fix sync, quorum,
validator-list or clock problems before touching the keys.

## Domain verification

Explorers and the Validator History Service show a domain as verified only
when both of these match (the same check as rippled's validator-keys tool):

| Where | What | Signed by |
|-------|------|-----------|
| Manifest (`[validator_token]`) | `sfDomain = <domain>` | master key |
| `https://<domain>/.well-known/xrp-ledger.toml` | `[[VALIDATORS]]` entry with `public_key` and `attestation` | master key |

The attestation is the master key's signature, in upper-case hex, over
`[domain-attestation-blob:<domain>:<master public key>]`.

IMPORTANT: only a manifest can carry a domain, so the validator must run with
`[validator_token]` instead of `[validation_seed]`. The master public key,
which is the validator identity, stays the same.

```bash
cd <directory holding validator-keys.json>   # ideally offline
quaxar validator-keys set-domain example.com
```

`set-domain` backs up the key file to `validator-keys.json.bak`, stores
`domain` and the next `token_sequence`, and prints the attestation and the new
token. Peers keep the manifest with the highest sequence, so every
`set-domain` raises it. Then:

1. Publish the TOML over HTTPS with `Access-Control-Allow-Origin: *`
   (`Content-Type: application/toml` is recommended).
2. Back up the config, replace `[validation_seed]` with the printed
   `[validator_token]`, run `quaxar --conf <cfg> config`, and restart.
3. Check that `quaxar validator-info` shows the domain and the new sequence.

`attest-domain` prints the attestation again for the stored domain.
`create-token` always issues sequence 1 with no domain, so use `set-domain`
for every later token.

With a token in place the master seed no longer needs to be on the validator.
Keep `validator-keys.json` offline; you need it to issue new tokens.

## Backups and key reuse

Keep at least one encrypted offline backup of `validator-keys.json`. A lost
seed cannot be recovered. Never run two validators with the same identity at
once: they can sign conflicting validations.

The `sign` and `revoke` actions are experimental. `revoke` does not produce a
rippled-compatible revocation manifest, so do not rely on it to retire a key.
