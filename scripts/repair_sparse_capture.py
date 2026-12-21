#!/usr/bin/env python3
"""Add read-only ledger entries a sparse fork capture is missing.

A capture from capture_fast.py / capture_sparse_replay.py holds the parent
state each transaction modified, but not every entry a transaction only reads.
Missing entries make the replay fail with results the network never saw:
terNO_DELEGATE_PERMISSION (Delegate), tefNO_TICKET (Ticket) or
tecNO_PERMISSION (PermissionedDomain). This script looks each transaction up on
a full-history mainnet server and adds those entries from the parent ledger.

It also writes <out>.results.json: for every transaction, the network's
TransactionIndex and TransactionResult, to compare with a replay trace.

usage: repair_sparse_capture.py <capture.jsonl> <out.jsonl> [--network-id N]
"""
import concurrent.futures
import hashlib
import json
import sys
import time
import urllib.request

RPC_SERVERS = ["https://s2.ripple.com:51234", "https://xrplcluster.com"]
B58 = "rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz"


def rpc(method, **params):
    body = json.dumps({"method": method, "params": [params]}).encode()
    last = None
    for attempt in range(12):
        server = RPC_SERVERS[attempt % len(RPC_SERVERS)]
        try:
            req = urllib.request.Request(server, body, {"Content-Type": "application/json"})
            out = json.load(urllib.request.urlopen(req, timeout=30))["result"]
            if out.get("error") in ("tooBusy", "slowDown"):
                raise TimeoutError(out["error"])
            return out
        except Exception as err:  # network errors and rate limits: back off and retry
            last = err
            time.sleep(min(8, 0.5 * (attempt + 1)))
    raise RuntimeError(f"{method} {params}: {last}")


def account_id(addr):
    n = 0
    for c in addr:
        n = n * 58 + B58.index(c)
    return n.to_bytes(25, "big")[1:21]


def sha512h(data):
    return hashlib.sha512(data).digest()[:32].hex().upper()


def ticket_key(account, seq):
    return sha512h(b"\x00T" + account_id(account) + seq.to_bytes(4, "big"))


def delegate_key(account, authorize):
    return sha512h(b"\x00E" + account_id(account) + account_id(authorize))


def credential_key(subject, issuer, cred_type_hex):
    return sha512h(b"\x00D" + account_id(subject) + account_id(issuer) + bytes.fromhex(cred_type_hex))


def touched_directory_roots(meta):
    """Root of every directory the network's metadata shows a transaction
    touching, plus the book directory of every offer it touched."""
    roots = set()
    for node in meta.get("AffectedNodes", []):
        body = next(iter(node.values()))
        fields = {**body.get("PreviousFields", {}), **body.get("FinalFields", {}), **body.get("NewFields", {})}
        # Owner directories are captured whole; only order-book directories
        # (they carry an ExchangeRate) can be partial.
        if body.get("LedgerEntryType") == "DirectoryNode" and fields.get("RootIndex") and "ExchangeRate" in fields:
            roots.add(fields["RootIndex"].upper())
        if body.get("LedgerEntryType") == "Offer" and fields.get("BookDirectory"):
            roots.add(fields["BookDirectory"].upper())
    return roots


def directory_pages(root, parent_seq):
    """Every page key of a directory, following IndexNext from the root."""
    keys, page, seen = [root], 0, set()
    node = ledger_entry_json(root, parent_seq)
    while node and int(node.get("IndexNext", "0"), 16) and len(keys) < 2000:
        page = int(node["IndexNext"], 16)
        if page in seen:
            break
        seen.add(page)
        key = sha512h(b"\x00d" + bytes.fromhex(root) + page.to_bytes(8, "big"))
        keys.append(key)
        node = ledger_entry_json(key, parent_seq)
    return keys


def ledger_entry_json(key, parent_seq):
    out = rpc("ledger_entry", index=key, ledger_index=parent_seq)
    return out.get("node")


def domain_credential_keys(domain_key, account, parent_seq):
    """A domain offer checks the account holds one of the domain's accepted
    credentials, so the replay needs each candidate Credential entry."""
    node = ledger_entry_json(domain_key, parent_seq)
    if not node:
        return set()
    keys = set()
    for entry in node.get("AcceptedCredentials", []):
        cred = entry.get("Credential", entry)
        keys.add(credential_key(account, cred["Issuer"], cred["CredentialType"]))
    return keys


def issue_json(amount):
    """Book side of an amount, as a hashable book_offers taker_gets/taker_pays."""
    if isinstance(amount, str):
        return json.dumps({"currency": "XRP"})
    if "mpt_issuance_id" in amount:
        return json.dumps({"mpt_issuance_id": amount["mpt_issuance_id"]})
    return json.dumps({"currency": amount["currency"], "issuer": amount["issuer"]})


def domain_book_keys(domain_key, gets, pays, parent_seq):
    """Offers in a permissioned domain's book, with their book directory pages
    and owners' trust lines are what offer crossing reads; the generic capture
    only fetches the open book."""
    out = rpc("book_offers", taker_gets=json.loads(gets), taker_pays=json.loads(pays),
              domain=domain_key, ledger_index=parent_seq, limit=400)
    keys = set()
    for offer in out.get("offers", []):
        keys.add(offer["index"].upper())
        keys.add(offer["BookDirectory"].upper())
        keys.add(sha512h(b"\x00a" + account_id(offer["Account"])))
        keys |= domain_credential_keys(domain_key, offer["Account"], parent_seq)
    return keys


def read_only_keys(tx):
    keys = set()
    account = tx.get("Account")
    if account and "TicketSequence" in tx:
        keys.add(ticket_key(account, int(tx["TicketSequence"])))
    if account and "Delegate" in tx:
        keys.add(delegate_key(account, tx["Delegate"]))
    if "DomainID" in tx:
        keys.add(tx["DomainID"].upper())
    return keys


def main():
    src, dst = sys.argv[1], sys.argv[2]
    network_id = int(sys.argv[sys.argv.index("--network-id") + 1]) if "--network-id" in sys.argv else None
    with open(src) as fh:
        manifest = json.loads(fh.readline())
        rows = [line for line in fh if line.strip()]
    have = {json.loads(r)["index"].upper() for r in rows}
    parent_seq = int(manifest["parent"]["ledger_index"])
    if network_id is not None:
        manifest["network_id"] = network_id

    def lookup(row):
        return row["hash"], rpc("tx", transaction=row["hash"], binary=False)

    results, wanted, domain_accounts, domain_books, dir_roots = {}, set(), set(), set(), set()
    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        for tx_hash, out in pool.map(lookup, manifest["transactions"]):
            tx = out.get("tx_json", out)
            meta = out.get("meta", {})
            results[tx_hash] = {
                "index": meta.get("TransactionIndex"),
                "result": meta.get("TransactionResult"),
                "type": tx.get("TransactionType"),
            }
            wanted |= read_only_keys(tx)
            dir_roots |= touched_directory_roots(meta)
            if "DomainID" in tx and tx.get("Account"):
                domain_accounts.add((tx["DomainID"].upper(), tx["Account"]))
                if tx.get("TransactionType") == "OfferCreate":
                    gets, pays = issue_json(tx["TakerGets"]), issue_json(tx["TakerPays"])
                    domain_books.add((tx["DomainID"].upper(), gets, pays))
                    domain_books.add((tx["DomainID"].upper(), pays, gets))
    for domain_key, account in sorted(domain_accounts):
        wanted |= domain_credential_keys(domain_key, account, parent_seq)
    for domain_key, gets, pays in sorted(domain_books):
        wanted |= domain_book_keys(domain_key, gets, pays, parent_seq)

    missing = sorted(wanted - have)

    def fetch(key):
        out = rpc("ledger_entry", index=key, ledger_index=parent_seq, binary=True)
        if out.get("error") == "entryNotFound" or "node_binary" not in out:
            return key, None
        return key, out["node_binary"]

    added = []
    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        for key, blob in pool.map(fetch, missing):
            if blob:
                added.append(json.dumps({"kind": "sle", "index": key, "data": blob}))

    # A directory page in the capture implies its root and sibling pages are
    # read too (offer placement walks to the last page; book crossing walks
    # every page at a quality). Add every page of each such directory.
    present = have | {json.loads(a)["index"] for a in added}
    roots = sorted(dir_roots)
    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        page_lists = list(pool.map(lambda r: directory_pages(r, parent_seq), roots))
    extra = sorted({k for pages in page_lists for k in pages} - present)
    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        for key, blob in pool.map(fetch, extra):
            if blob:
                added.append(json.dumps({"kind": "sle", "index": key, "data": blob}))

    rows = sorted(rows + [a + "\n" for a in added], key=lambda r: json.loads(r)["index"])
    with open(dst, "w") as out:
        out.write(json.dumps(manifest) + "\n")
        out.writelines(r if r.endswith("\n") else r + "\n" for r in rows)
    with open(dst + ".results.json", "w") as out:
        json.dump(results, out)
    print(f"{src}: {len(manifest['transactions'])} txs, {len(missing)} read-only keys missing, "
          f"{len(added)} entries added")


if __name__ == "__main__":
    main()
