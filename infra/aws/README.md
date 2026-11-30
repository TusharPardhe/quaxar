# quaxar AWS testnet node

`provision-testnet.sh` creates one persistent quaxar node on the public XRPL
testnet in `us-east-1`. `setup-testnet.sh` is the bootstrap script it runs on the
instance.

## What it builds

| Part | Setting |
| --- | --- |
| Instance | `m7i.xlarge` on demand (4 vCPU, 16 GiB, not burstable), Ubuntu 24.04 amd64 |
| Disk | 200 GiB encrypted gp3 root volume, 3,000 IOPS, 125 MB/s, `DeleteOnTermination=false` |
| Network | Default VPC `vpc-04f8eca17bff44359`, subnet `subnet-0b98157ee9b7d691a` (`us-east-1a`), with an Elastic IP written to `[overlay] public_ip` so the peer address survives stop/start |
| Ingress | TCP 51235 (peer) open to all; TCP 22 only from `SSH_CIDR`. RPC 5005 and WebSocket 6006 listen on `127.0.0.1` and are reached through SSH forwarding |
| Ledger | `network_id 1`, fjall store at `/var/lib/quaxar/db/fjall`, `online_delete = 256`, `ledger_history = 256`, `node_size = medium`, testnet amendments from `testnet-amendments.txt` |
| Service | `quaxar.service` under systemd, running as user `quaxar` |
| Logs | Bootstrap output in `/var/log/quaxar-bootstrap.log`; the built commit in `/etc/quaxar/build-info` |

The node does not validate. To make it a validator, install a protected
`[validation_seed]` yourself and restart the service. The scripts never
generate, copy or print validator secrets, and no private key is copied to the
instance.

The generated systemd unit sets `LimitNICE=-15`, so the consensus thread can
raise itself to nice -15 (see [RUNNING.md](../../docs/RUNNING.md#systemd-service)).

## Safety

- Rerunning the provisioner finds the existing security group and Elastic IP
  by name. It refuses to move an Elastic IP attached to an unknown instance.
- The bootstrap script is for fresh hosts with the standard `/var/lib/quaxar`
  layout. It is not a general upgrader. If it finds a legacy `xrpld` service,
  data or log directory, or config, it stops before touching services or
  ownership; migrate by hand as described in
  [RUNNING.md](../../docs/RUNNING.md). Do not rerun it on a customised host
  without a rollback plan.
- The service is enabled only after `quaxar config` passes and a local
  `server_info` call answers. That wait is 180 seconds by default; set
  `RPC_READY_TIMEOUT_SECONDS` (1 to 900) in the bootstrap environment to change
  it.

## Provision

The EC2 key pair `quaxar-testnet-2026` must exist in `us-east-1` and match
`~/.ssh/quaxar-testnet-2026.pem`. Restrict SSH to your own address:

```bash
cd infra/aws
SSH_CIDR="$(curl -fsS https://checkip.amazonaws.com | tr -d '\n')/32" \
QUAXAR_REF=main \
./provision-testnet.sh
```

`QUAXAR_REF` is the branch to build. Its default in the script is
`pr/preferred-lcl-mode-promotion`, an old branch, so set it explicitly.

The script prints the instance ID, Elastic IP allocation ID, public IP and an
SSH command. It uses a fixed Canonical Ubuntu 24.04 AMI. Override `AMI_ID`,
`SUBNET_ID`, `VOLUME_SIZE_GIB` or `INSTANCE_TYPE` only if you mean to change
the deployment.

## Verify

The first Rust build takes several minutes. EC2's `instance-status-ok` does not
mean bootstrap has finished, and a successful bootstrap RPC check means only
that the service answers, not that it is synced.

```bash
ssh -i ~/.ssh/quaxar-testnet-2026.pem ubuntu@<elastic-ip> \
  'sudo tail -f /var/log/quaxar-bootstrap.log'

ssh -i ~/.ssh/quaxar-testnet-2026.pem ubuntu@<elastic-ip> \
  'sudo systemctl status quaxar --no-pager; sudo cat /etc/quaxar/build-info'

ssh -i ~/.ssh/quaxar-testnet-2026.pem -L 5005:127.0.0.1:5005 ubuntu@<elastic-ip>
curl -sS http://127.0.0.1:5005 -d '{"method":"server_info","params":[{}]}'
curl -sS http://127.0.0.1:5005 -d '{"method":"ledger_closed","params":[{}]}'
curl -sS http://127.0.0.1:5005 -d '{"method":"fetch_info","params":[{}]}'
curl -sS http://127.0.0.1:5005 -d '{"method":"get_counts","params":[{}]}'
```

Before using the node as a validator, check several times that the closed,
validated and published ledgers and the coordinator phase advance together
without repeated mode changes. Memory grows at first as shared caches fill;
that is not a readiness signal. On an empty database the node may close a short
local chain until the network's current ledger is fetched and installed.

For a deployment record, keep the binary checksum, build commit, unit and
config paths, and recent mode-change log lines. Redact validator seeds and all
other credentials.

## Stop and remove

Stopping the instance ends compute charges and keeps the static IP. The Elastic
IP and the 200 GiB volume still cost money. To remove everything: terminate the
instance, delete the tagged EBS volume, release the Elastic IP, and delete the
tagged security group once nothing else uses it.
