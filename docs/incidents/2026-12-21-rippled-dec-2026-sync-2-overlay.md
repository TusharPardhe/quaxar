# rippled December 2026 sync, group 2: overlay, node store, SHAMap, crypto

Branch `syncdec2/overlay`, based on `d9090bf2`. Each rippled commit below was
read in full and compared with the quaxar code that does the same job.

## Summary

| rippled | Title | Result | Why | Test |
|---|---|---|---|---|
| 53010d7515 (#8656) | Cap the nodes getNodeFat appends to a reply | Ported | quaxar's `get_node_fat` walked the whole subtree below a requested node before the reply loop truncated it at 12,288 nodes. A peer could make one TMGetLedger walk and serialize far more nodes than it is sent. The walk now stops at the room left in the reply (`HARD_MAX_REPLY_NODES - nodes.len()`), in both reply builders (`bootstrap.rs` `shamap_reply_nodes` and `loaded_ledger_runtime.rs`). The bytes sent to peers do not change: the result is a prefix of the uncapped walk, which was already cut there. | `shamap` `owners::sync::tests::get_node_fat_capped_does_not_grow_past_max_nodes` |
| eea1de234e (#8827) | Restore the batch write limit in BatchWriter::store | Already done | quaxar's `BatchWriter::store` already waits on `batch_write_limit_size` (65,536), not the 256 preallocation size. Test added to keep it that way. | `nodestore` `batch_writer_store_queues_past_the_preallocation_size` |
| 0ace6d54ab (#8590) | Remove SHAMap overhead on hot paths | Not ported | Two of the three overheads do not exist in quaxar: `SHAMapNodeId` is a plain `Copy` struct with no instance counter, and `fetch_node_nt_with_family` does not canonicalize a node the store already canonicalized. The third, an inline small vector for the 12-deep path stack, would mean a new dependency for a perf-only change; quaxar's path is a `Vec`. | none |
| 8e03be8a4d (#8710) | Remove custom DER parsing and canonicality checking code | Already done (tests added) | No change in which signatures are accepted (see below). quaxar already uses libsecp256k1's strict DER parser and `normalize_s`, which is what rippled moved to. Crafted-signature tests added. | `protocol` `crypto::sign::tests::verify_digest_rejects_non_strict_der_of_a_valid_signature`, `verify_digest_rejects_malformed_der`, `verify_digest_accepts_high_s_only_when_not_fully_canonical`, `verify_rejects_ed25519_s_at_or_above_the_group_order` |
| f56b3e2cea (#8943) | Fix the defects that a MemorySanitizer build with libc++ finds | Not applicable (test added) | All four fixes are C++ memory issues: dangling bucket pointers in `aged_unordered_container`, a moved-from SQLite session, a test scheduler, and `STAmount::set(INT64_MIN)` negating a signed value (undefined behaviour, but in practice it gave the right magnitude). None changes output on a real build. quaxar uses `unsigned_abs`, which is correct for `i64::MIN`; a test pins that. | `protocol` `amounts::st_amount::tests::negative_integer_keeps_its_magnitude` |
| b407668ebc (#8747) | Verify trimming unknown protobuf message fields | Already done (test ported) | prost drops unknown fields on decode, and quaxar re-encodes before relaying. The test sends TMGetLedger, TMEndpoints, TMGetObjectByHash and a compressed TMLedgerData with two unknown fields at the top level and in every nested message, and checks the decoded message re-encodes to the original bytes. | `overlay` `transport::message::tests::unknown_fields_are_trimmed_and_known_fields_kept` |
| daa84b50c9 (#8750) | Reject validations that are not in canonical field order | Already done | quaxar ported the canonical-order check with rippled 3.5.0 d58e19e42a and has a test for it (`protocol_stvalidation_rejects_fields_out_of_canonical_order`). A reordered validation is charged `FEE_INVALID_DATA` and dropped. See open question 1 on the suppression key. | existing |
| b467b9f7bf (#8749) | Cover the untrusted manifest cache cap | Not ported (superseded) | The test covers the simple untrusted-manifest cap. rippled later replaced that cap with live and probation tiers (3d0dfea2bf, merged from release/3.5.x) and deleted this test file. quaxar already has the tier model and its own tests in `xrpld/app/tests/state/manifest_tiers.rs`. | none |
| ed272d32d3 (#8748) | Cover variable-length prefix boundaries | Ported (bug fixed) | The new tests lock in rippled 3.5.0 e20f448a71, which quaxar had only half ported. A 3-byte length header can state up to 929,984 bytes, but the encoder writes at most 918,744. rippled refuses the rest; quaxar accepted them in all three of its decoders (`Serializer::decode_vl_length_3`, `ledger_entry_codec` `read_variable_length`, `SleView::decode_vl_length`). That is a parse difference: a blob with such a field parses in quaxar and fails in rippled. All three now refuse it. The same commit makes `STValidation::isValid` return false, without caching, when re-serializing the signed fields fails; quaxar panicked there. Ported too. | `protocol` `serializer_decode_vl_length_refuses_lengths_the_encoder_cannot_write`, `serializer_add_vl_round_trips_at_each_header_boundary`, `read_variable_length_refuses_lengths_the_encoder_cannot_write`, `decode_vl_length_refuses_lengths_the_encoder_cannot_write`, `protocol_stvalidation_is_valid_absorbs_a_serialization_failure_without_remembering_it` |
| 28b97f4aa8 (#8914) | Add tests for the blob conversions and the WAL checkpointer | Not applicable | quaxar has no soci blob layer; rusqlite reads and writes whole values. quaxar has no WAL hook or checkpointer job. It relies on SQLite's built-in auto-checkpoint, which uses the same 1,000-page threshold but runs on the writing thread. Not consensus-relevant. | none |

Each fix was checked by reverting the source change and confirming the new
test fails.

## Does 8e03be8a4d change which signatures are accepted?

No. Before the commit, rippled's `verifyDigest` accepted a secp256k1
signature only if both its own `ecdsaCanonicality` check and libsecp256k1's
`secp256k1_ecdsa_signature_parse_der` accepted it. After the commit only the
libsecp256k1 parser runs. The only signatures the custom check rejected and
the library parser accepts are ones that libsecp256k1 then refuses to verify:

- Total size outside 8 to 72 bytes. The library parser refuses non-minimal
  lengths and padding, so a longer encoding needs an R or S of 2^256 or more,
  which overflows. The library zeroes an overflowing value, and a zero R or S
  never verifies.
- R or S equal to zero, or at least the group order n. These parse, but
  `secp256k1_ecdsa_verify` always fails for them.
- Negative integers, extra leading zeros, long-form or indefinite lengths,
  wrong tags and trailing bytes. Both parsers refuse these.

High S is handled the same way before and after. The old check called a
signature "fully canonical" when S <= n - S, which is S <= (n-1)/2 because n
is odd. libsecp256k1's `normalize` reports high S when S > (n-1)/2. With
`mustBeFullyCanonical` set, a high-S signature is refused. Without it, S is
normalized and the signature verified. Transactions always verify with the
flag set; validations use their `vfFullyCanonicalSig` flag; the peer
handshake and proposals pass false.

The Ed25519 part of the commit only rewrites the S < L check. The result is
the same.

quaxar's `verify_digest` already matches the new code. It parses with the
`secp256k1` crate's `Signature::from_der`, which calls the strict libsecp256k1
parser (not `from_der_lax`), and normalizes S. For the fully-canonical case it
refuses a signature whose normalized DER differs from the input. For any input
the strict parser accepts, that means high S, or an out-of-range R or S that
would fail verification anyway. The tests above build mutated encodings of a
valid signature (extra zero padding, long-form lengths, trailing bytes,
indefinite length, wrong sequence length) and a high-S copy. Switching quaxar
to `from_der_lax` makes `verify_digest_rejects_non_strict_der_of_a_valid_signature`
fail, so the test detects a lax parser.

## Test runs

- `cargo test -p shamap`: pass.
- `cargo test -p nodestore`: pass.
- `cargo test -p protocol`: pass.
- `cargo test -p overlay`: pass.
- `cargo test -p app --lib`: 917 passed, 3 ignored.
- `cargo test -p app --test all`: 7,528 passed, 4 ignored, 0 failed.

## Open questions

1. Validation suppression order. rippled develop (daa84b50c9) parses a
   validation before it registers its suppression key, so a malformed or
   reordered validation leaves no HashRouter entry. quaxar follows rippled
   3.5.0 d58e19e42a: it registers the raw-bytes key before parsing and flags
   the key bad when parsing fails, so a repeat is charged without a second
   parse. Both charge `FEE_INVALID_DATA` and drop the message. Which one
   quaxar should follow depends on what release/3.5.x and develop settle on.
2. The VL length fix (e20f448a71) belongs to the 3.5.0 sync and was missed
   there. Other 3.5.0 serializer changes may be worth checking for the same
   kind of partial port.
3. 0ace6d54ab's inline path stack is not ported. If SHAMap lookups show up in
   profiles, a small-vector path (with `smallvec` or a fixed array) is the
   matching change.
