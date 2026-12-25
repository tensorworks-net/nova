# Nova Peer-to-Peer Protocol

**Wire version 3** · Project specification

## Abstract

Nova distributes versioned file collections among peers. Each signed version
identifies a directory with two independent trees. One maps stable IDs
to metadata for files and folders. The other identifies ranges and blocks that peers can store
and serve independently. A reader can verify a single result using the
verified signing history and a path through the directory.

A peering key restricts distribution. A separate encryption key lets a
publisher authorize storage without granting access to file contents.
Neither key grants publishing rights.

## Contents

1. [Conventions](#1-conventions)
2. [Signed indexes](#2-signed-indexes)
3. [Directory and trees](#3-directory-and-trees)
4. [Private indexes](#4-private-indexes)
5. [Peer discovery](#5-peer-discovery)
6. [Peer connections](#6-peer-connections)
7. [Object transfer](#7-object-transfer)
8. [Remote procedures](#8-remote-procedures)
9. [Search](#9-search)
10. [Preservation groups](#10-preservation-groups)
11. [Provider blocks](#11-provider-blocks)
12. [Peer population](#12-peer-population)
13. [Security considerations](#13-security-considerations)
14. [References](#14-references)

[Appendix A. Encoding examples](#appendix-a-encoding-examples)

## 1. Conventions

The key words MUST, MUST NOT and MAY have the meanings
defined in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119.html) and
[RFC 8174](https://www.rfc-editor.org/rfc/rfc8174.html) only when capitalized.

The base exchange consists of an encrypted handshake, a request for a signed version
and requests for the objects it references. A client can start with a known
address and version hash. Discovery, remote search, coordinated replication,
population estimates and external providers are optional. The requirements
for each feature apply to peers that use it. A peer MUST reject an access
mode it cannot enforce. Storage layout, replication budgets and user
interfaces are outside the scope of this specification.

| Notation | Meaning |
| --- | --- |
| `a ∥ b` | Concatenate byte strings in the stated order |
| `b[n]`, `hash` | Exactly n bytes, and exactly 32 bytes, respectively |
| `u8`, `u16`, `u32`, `u64` | Unsigned integer with the indicated bit width |
| `BE32(x)`, `LE64(x)` | Fixed-width big-endian or little-endian integer, likewise for other widths |
| `Z(n)` | n zero bytes |
| `hex(x)` | Two lowercase hexadecimal digits per byte, without a prefix |
| `H(x)` | 32-byte BLAKE3 digest |
| `D(c, x)` | BLAKE3 derive_key with context c and key material x |
| `K(k, x)` | BLAKE3 keyed hash of x with key k |
| `C(x)` | Deterministic DAG-CBOR encoding of x |

Quoted literals denote their exact UTF-8 bytes without a terminator.
Lengths and offsets count bytes. Integers in CBOR use the shortest encoding
for their value. Lists and maps have definite lengths. Map keys are unique
text strings ordered by encoded length, then bytewise. Floating-point
values are finite binary64 numbers.

In record definitions, `field?` means the field is omitted when absent.
A nullable field is always present. `[T]` denotes an array of T. A tagged
variant is a one-entry map whose text key names the variant. Readers MUST
reject malformed or noncanonical encodings, trailing bytes, nesting beyond
32 containers and catalog objects larger than 64 KiB. Smaller limits below
take precedence.

## 2. Signed indexes

A **version** is the byte `0x02` followed by a DAG-CBOR map. Its version
hash is `H` of the complete object, including this byte and the signature.
The first version, or **genesis**, establishes the permanent index ID.

| Field | Type | Value |
| --- | --- | --- |
| `kind` | text | `"index"` |
| `name` | text | Index name, 1–60 Unicode scalar values |
| `directory` | hash | Directory object ID |
| `count` | u64 | Live entries, at most 10¹². A folder is one entry |
| `seq` | u64 | Sequence number, 0–100,000 |
| `index_id` | hash or null | Genesis hash |
| `prev` | hash or null | Immediately preceding version hash |
| `peering`, `encryption` | hash or null | Independent key commitments from [§4](#4-private-indexes) |
| `signer` | b[32] | Founding Ed25519 public key |
| `sig` | bytes | Ed25519 signature (64 bytes), empty for shared publishing |
| `authority?` | map | Shared publishing rules and signatures (§2.3) |

Names MUST exclude leading and trailing whitespace, control characters,
U+061C, U+200E, U+200F, U+2028–U+202E and U+2066–U+2069.

### 2.1. Signature input

When `authority` is absent, let `N` be the UTF-8 bytes of `name`. Let `value(null) = Z(32)` and
`value(x) = x` for a hash. Let `mark(null) = 0x00 ∥ Z(32)` and
`mark(x) = 0x01 ∥ x` otherwise. Sign the following byte string with Ed25519.

```text
"nova-index-v3" ∥ LE32(length(N)) ∥ N ∥ directory
∥ LE64(count) ∥ LE64(seq) ∥ value(index_id) ∥ value(prev)
∥ mark(peering) ∥ mark(encryption)
```

### 2.2. Chain validation

1. Verify the requested hash. Strictly verify signatures and permissions under §2.1 or §2.3.
2. At sequence zero, require null `index_id` and `prev`. Use this version's
   hash as the index ID.
3. For every successor, require both hashes, a sequence increment of one
   and the same index ID, signer and commitments. Follow `prev` to genesis
   or a previously verified ancestor.
4. When advancing an accepted head, require the previous head on the new
   chain. A higher sequence number alone cannot resolve a fork.

A reader MUST reject a failed check. Acceptance of a new publisher key is
a local trust decision independent of signature verification.

### 2.3. Shared publishing

An optional manifest extension leaves object addressing and transport unchanged.
The permanent ID is still the 32-byte genesis hash. Older readers reject
manifests using this extension. The founding key stays fixed for trust and
identification, even after its permissions change.

```text
authority = {policy: Policy, next_id: u64, signers: [text], signatures: [b[64]]}
Policy    = {publish: Quorum, mint: Quorum, revoke: Quorum, root: Quorum}
Quorum    = {keys: [text], required: u64}
```

Keys and signers are lowercase hex Ed25519 public keys. Reject invalid or
weak keys. Each list MUST be strictly sorted with no duplicates. Each role
allows at most 64 keys. Its threshold MUST be between 1 and the number of
keys. Empty mint and revoke lists with threshold 1 disable those grants.
A key may hold multiple roles. The signing list has 1 to 128 keys with
exactly one corresponding signature each.

Set `sig` to empty bytes and `authority.signatures` to an empty array.
Each signer signs `"nova-index-v4" ∥ 0x02 ∥ C(manifest)` in this form.
The signing roster, founding key and all policy fields remain in the
message. Strictly verify every signature at its corresponding position.
The version hash includes the completed signatures. Verifying signatures
on a successor alone does not establish permission to publish it.

* Genesis requires both root and publish thresholds. The founding key
  MUST be a signing member of the initial root role.
* A version without this extension gives its founding key all four roles
  with threshold 1. Once present, the extension MUST remain present.
* Each successor uses **its parent's policy** for authorization. An
  unchanged policy requires the publish threshold. A changed policy MUST
  retain the name, directory and count. The previous root threshold
  authorizes any valid policy change. Otherwise only publish membership
  may change. Adding members requires the mint threshold and removing
  members requires the revoke threshold. A replacement requires both.
* `next_id` is the next unused file ID in the range 1 through 2⁶³−1.
  It MUST never decrease and MUST remain unchanged for policy changes
  when the previous manifest has a counter. Working copies reject live
  entries at or beyond this counter.

Each change takes effect for subsequent versions. All prior approvals
remain verifiable against the policies in effect at the time. A client
MUST NOT use a higher sequence alone to select between conflicting
branches. Disconnected signers can produce concurrent versions.

## 3. Directory and trees

An object ID is `H` of the exact stored bytes. The directory, configuration
and tree nodes have no type byte. Each `Link` is a map with `root: hash`
and `count: u64`. The count covers all items below the link.

```text
Directory = {format: 3, schema: hash, metadata: Link, content: Link,
             bridged: u64, external_only: u64}
Config    = {schema: map<text, text>, depth: u8, semantics: Profile}
Profile   = {class: text, properties: map<text, Property>,
             about: map<text, value>, source: text or null}
Property  = {iri: text, label?: text, required: bool, single: bool, allowed: [text]}
Node      = {branch: [Child]} or {leaf: [Item]}
Child     = {digit: u8, link: Link}
```

`Directory.schema` addresses the stored Config. The metadata count MUST
equal the signed entry count. The content count MUST NOT exceed 2⁵².
`bridged` counts entries represented by provider blocks and `external_only`
counts entries with contents missing from the content tree. These sets are
disjoint and their sum MUST NOT exceed `count`.

For a nonempty tree, publishers subdivide until they reach `Config.depth`
(0–6 digits, default 1) and each leaf fits the limits in
[§3.2](#32-traversal-and-validation). An empty tree is a single empty leaf.

The schema declares up to 128 metadata fields. Names occupy 1–128
bytes and exclude `id`, `name`, `size` and `added_at`. Valid types are
`text`, `keyword`, `integer`, `unsigned`, `number`, `boolean`, `date`,
`timestamp` and `reference`. Both text types accept strings.
The two integer types accept signed and unsigned 64-bit values, respectively.
`number` accepts integers and finite binary64 values. Use calendar dates
and RFC 3339 timestamps. Normalize timestamps for comparison under
[§9.1](#91-query-encoding-and-comparison).
Each non-null value of a declared field MUST match its type.
An empty schema is valid. References MUST be absolute IRIs of at most
4,096 UTF-8 bytes and exclude controls and the directional characters
excluded from names. Preserve their exact spelling.

### Semantic metadata

Each property maps a top-level local schema key to an RDF predicate.
An optional `label` supplies the publisher's display name. Omit empty labels.
A label is at most 256 UTF-8 bytes and excludes control and directional
formatting characters. With no label, readers can derive a name from the
predicate. The expanded IRI identifies the property across indexes.
Display names need not be unique and have no effect on query matching.
A mapped key MUST NOT start with `@` or contain whitespace, controls,
directional formatting, periods, colons, double quotes or comparison
operators. Expanded predicates MUST be unique within the mapping.
Class (when nonempty), property IRIs and keys in `about` are absolute
IRIs after the following prefix substitutions. No context is fetched.

| Prefix | Expansion |
| --- | --- |
| `dct:` | `http://purl.org/dc/terms/` |
| `schema:` | `https://schema.org/` |
| `skos:` | `http://www.w3.org/2004/02/skos/core#` |
| `rdf:` | `http://www.w3.org/1999/02/22-rdf-syntax-ns#` |
| `rdfs:` | `http://www.w3.org/2000/01/rdf-schema#` |
| `xsd:` | `http://www.w3.org/2001/XMLSchema#` |
| `sh:` | `http://www.w3.org/ns/shacl#` |

A mapped value is a scalar or a flat list of non-null scalars. Missing,
null and empty lists have no values. A required field MUST have a value.
A single field MUST have at most one value. A nonempty `allowed` list
restricts text, keyword or reference fields to exact members of the list.
`about` describes the index using literals, single-key `{"@id": IRI}`
objects or lists of these values. `source` can name a public vocabulary
version by its hexadecimal hash. The full mapping is included in Config.

For RDF export the graph name is `nova:version:<version-hash>`. Identify
the index by `nova:index:<index-id>` and append `/entry/<decimal-id>` for
each entry. Link to `nova:content:<root>` where present and identify the
founding key as `nova:publisher:<public-key-hex>`. The same content in two
indexes can carry different assertions. Unmapped fields have predicates
scoped to the index under `/property/` with form-url-encoded keys.
An entry's explicit class supplements its structural types. References
become IRI objects. Names, literals and identifiers do not trigger network
access. The signed DAG-CBOR is authoritative for the graph.

### 3.1. Partition keys

Each item is a tagged map. The tag selects the tree, value fields and key
derivation. Use the hexadecimal form of the derived hash to traverse the tree.

| Tree | Tag | Value fields | Key |
| --- | --- | --- | --- |
| Metadata | `file` | `id: u64, added_at: u64, manifest: hash` | `D("nova metadata v3", BE64(id))` |
| Content | `range` | `root: hash, size: u64, start: u64` | `D("nova range v3", root ∥ BE64(start))` |
| Content | `block` | `block: Block, hint: hash, hint_size: u64, ordinal: u64` | `D("nova block v3", C(block))` |

Publishers assign increasing positive IDs and MUST NOT reuse them.
A permanent entry reference `nova:index:<index-id>/entry/<decimal-id>`
continues to name the same entry after removal. Readers can walk the
verified predecessor chain to find its last record. The immediately
following publication is the removal version. Missing partitions or
unavailable records do not prove removal.

A reference `nova:version:<version-hash>/entry/<decimal-id>` identifies
only that signed snapshot of the entry. Readers MUST NOT substitute
another version if the entry is absent or unavailable. The hash of
version zero is also the index ID, so the prefix is significant. The RDF
subject of an entry remains its permanent IRI in every named graph.

`added_at` is the time of addition in Unix seconds. Both values are at
most 2⁶³ − 1. Each native file has one range per MiB, starting at zero.
`size` is the full file length and `start` MUST be less than `size` and
aligned to 1 MiB. The last range can be shorter. Empty files have no
ranges. Identical files share ranges. A folder contributes the ranges of its
file list and of every file in it. [§11](#11-provider-blocks) defines `Block`.

### 3.2. Traversal and validation

A prefix contains 0–32 lowercase hexadecimal digits. The empty prefix
selects the root. Follow the next digit at each branch. When the prefix
ends, visit all descendants. When a leaf occurs first, filter its items by
the remaining digits. An absent child proves that no key has that prefix.
An unavailable child leaves the result unknown.

For each node the reader MUST check the link hash, a 32 KiB size limit
and the following invariants.

- A branch has 1–16 children at depth less than 32. Digits are strictly
  increasing in the range 0–15. Child counts are positive and sum to the
  parent count without overflow.
- A leaf has 0–128 items and its length equals the link count. Keys are
  strictly increasing and share the path prefix. Each item belongs to the
  selected tree and satisfies its field constraints.

### 3.3. File manifests

The `manifest` field addresses the following map prefixed with byte `0x04`.
With encryption enabled, seal both as one record. `Source` is a tagged map
whose tag names an external source or, under [§3.5](#35-listed-indexes),
another index.

```text
File     = {name: text, size: u64, fields: map<text, value>,
            root?: hash, source?: Source, files?: FileList, plain?: hash}
FileList = {root: hash, size: u64, count: u64, words: text, plain?: hash}
```

The file name occupies 1–4,096 bytes and excludes NUL. Size is less than
2⁵⁶ bytes. `fields` contains JSON-compatible values. At least one of `root`,
`source` and `files` MUST be present. A native root authenticates the complete
stored file. If both are present, the content tree uses native ranges.
See [§4](#4-private-indexes) for encryption and [§11](#11-provider-blocks)
for external sources.

### 3.4. Folders

A manifest with `files` describes a folder. It omits `root` and `plain`,
its `fields` describe the folder as a whole, and its size is the sum of its
file sizes. `FileList` addresses a separate native object, so a reader can
search and list folders without fetching their contents. The object is a
DAG-CBOR array of 1–250,000 entries in at most 64 MiB, retrieved like
a file.

```text
FolderFile = {path: text, size: u64, root?: hash, file?: u64, plain?: hash}
```

- `path` occupies 1–4,096 bytes. Its components are separated by `/`,
  are nonempty, exclude NUL and are neither `.` nor `..`. Paths are strictly
  increasing in byte order.
- `root`, `size` and `plain` have the same meaning as in a file manifest.
- `file` is the file's index in the torrent. It is present if and only if
  the folder has a torrent, including a torrent inside a `usenet` or `mirrors` source.
  `root` can be absent only in that case.

`count` is the number of entries. `words` holds distinct lowercase
alphanumeric terms from the paths, separated by single spaces, in at most
16 KiB. A publisher MAY omit terms that do not fit.

A reader MUST verify the list's root, its canonical encoding, every
constraint above, the entry count and the size total before using any entry.
It can then retrieve any subset of the files. Path separators and names
reserved by the local system need further sanitizing before files are written.

### 3.5. Listed indexes

An entry can stand for another index. Its `source` has the tag `index`
and the following value.

```text
Source value = {id: hash, version: hash}
```

`id` is the permanent index ID and `version` is the hash of one of its
versions, preferably the latest at publication. The manifest MUST have size
zero and omit `root`, `plain` and `files`. It has no items in the content
tree and counts in neither `bridged` nor `external_only`. `name` is the
listed index's name at publication, for display only.

The listed index MUST be public, with null commitments. The entry carries no
keys. To follow it, retrieve `version`, validate its chain and require the
index ID to equal `id`. A new publisher key still needs local approval.
Listing an index is no statement about its publisher. Readers MUST NOT
follow or traverse listed indexes automatically, since they can form cycles.

## 4. Private indexes

At creation the publisher MAY select either or both of two independent
random 32-byte keys. Their commitments are fixed for the life of the index.

| Key | Signed field | Value when present | Authority |
| --- | --- | --- | --- |
| Peering `P` | `peering` | `D("nova peering commitment v1", P)` | Exchange data in the matching private session |
| Encryption `E` | `encryption` | `D("nova encryption commitment v1", E)` | Read file manifests, configuration and file contents |

A missing key at creation gives a null commitment. A publisher missing a
required key MUST stop publication. When either commitment is present,
`bridged` and `external_only` MUST be zero and manifests MUST omit `source`,
except for [listed indexes](#35-listed-indexes).

### 4.1. Peering and aliases

A server MUST isolate each peering key's objects, inventories and indexes
from public data and from every other key. It MUST serve peered data only
under the matching key in a [private session](#62-private-sessions).
An out-of-scope request gives the same result as an unavailable object.
Readers MUST require the signed peering commitment to match the selected
scope, including a null commitment for public data.

Define `alias(x) = x` without peering and
`alias(x) = K(D("nova private topic v1", P), x)` otherwise.
For index ID `i` and version hash `v`, derive the following values.

```text
I         = alias(i)
V         = alias(v)
topic     = D("nova gossip topic v1", I)
partition = D("nova partitions v3", V)
pad       = K(D("nova gossip head v1", I), LE64(seq))
sealed    = hex(v XOR pad)
```

A receiver recovers `v` by decoding `sealed` and applying the same XOR.
The receiver MUST validate the signed chain before accepting that head.

### 4.2. Record encryption

When `E` exists, seal the Config and each file manifest separately. Include
the file type byte in the plaintext. Prefix the plaintext with its BE32
length and append the minimum number of zero bytes needed to reach a
multiple of 256 bytes. Call the result `padded`.

```text
nonce  = first 24 bytes of K(D("nova encrypted record nonce v1", E), padded)
key    = D("nova encrypted record v1", E)
stored = nonce ∥ XChaCha20-Poly1305(key, nonce, padded, empty)
```

The final argument is associated data. The output includes a 16-byte
authentication tag. Hash the complete stored record, which MUST fit in
64 KiB. Reject an invalid tag, inconsistent length or nonzero padding.

### 4.3. File encryption

With encryption, `plain = H(plaintext file)` and `root = H(ciphertext file)`
are both required. Without encryption, `plain` MUST be absent. The same
rules apply to a folder's file list and to each file in it.

Derive the file key as `K(D("nova encrypted file v1", E), plain)`. For
each 1 MiB range, restart XChaCha20 at counter zero with the file key and
nonce `BE64(range number) ∥ Z(16)`. Range numbers start at zero. Encryption
preserves the length. Verify the stored bytes against the authenticated
root before use and the complete plaintext against `plain` before delivery.

A peer without `E` can validate and serve stored bytes. Search on an
encrypted index MUST run locally. Clients MUST NOT issue `Search`, `Top`
or `Group` for it and servers MUST refuse those requests.

### 4.4. Invites

A keyless invite is `hex(v)`. Clients SHOULD also accept the `nova:index:`
URL of an index or of one of its entries (section 3, Semantic metadata) and
use its index ID. A client that opens these URLs for other programs MUST NOT
follow an index from one without asking the user.

For a keyed invite, construct the ASCII `body` from `hex(v)`, then append
`"-p" ∥ hex(P)` if sharing the peering key and `"-e" ∥ hex(E)` if sharing the
encryption key. A storage peer can receive just the peering key.

```text
sum    = hex(first 4 bytes of D("nova invite checksum v1", body))
invite = "nova-invite-" ∥ body ∥ "-" ∥ sum
```

Only the body enters the checksum. Readers MUST reject a bad checksum,
duplicate key types and unknown key types. Check the supplied keys against
the signed commitments before using them to access the index.

## 5. Peer discovery

LAN and unicast discovery use one space-delimited ASCII message per UDP datagram. Ignore
unknown versions and malformed messages. `session` is a random u64 rendered
as 16 hexadecimal digits, renewed when the listener's identity changes.
`port` denotes the advertised TCP port. Ports, sequence numbers and numeric
challenges are unsigned decimal. Ports are in the range 1–65,535.

### 5.1. LAN discovery and head announcements

```text
NOVA3 HELLO <session> <port>
NOVA3 PING <session> <challenge> [<hex(ticket)>]
NOVA3 PONG <session> <challenge> [<hex(seal)>]
NOVA3 WANT <session> <hex(topic)> <seq> <sealed>
NOVA3 HAVE <session> <hex(topic)> <seq> <sealed>
```

1. Announce `HELLO` every two seconds on UDP port 47474, by turns to IPv4
   multicast `239.255.42.99` and to IPv4 broadcast. Use both for the first
   announcement and for the one after a new peer appears. Join, multicast
   and broadcast on every IPv4 interface that is up, other than loopback
   and point-to-point links. A default route is not required.
2. Send `PING` with a fresh random u64 to the source UDP endpoint. Require
   `PONG` from the same endpoint with the challenge echoed and the
   responder's session.
3. Connect to the source IP at the advertised TCP port. Complete
   the handshake in [§6.1](#61-encrypted-handshake) and require the announced session before listing the
   peer or acting on its gossip.

A new session MUST pass a fresh challenge before replacing a live entry.
Ignore port changes under a verified live session. Count each peer ID once
and exclude the local ID. Nova's default timers retire silent endpoints
after eight seconds, check the identity again after 60 seconds and expire
its proof after 90 seconds.

A `PONG` can renew the proof without a new connection. During the first check,
request a ticket ([§7](#7-object-transfer)). It is a random 16-byte `ticket`
and a 32-byte `ticket_key` that only the two peers know. Name the ticket in a
`PING` once the proof is 20 seconds old. The responder adds

```text
seal = first 16 bytes of K(ticket_key, BE64(session) ∥ BE64(challenge))
```

with its own session. A correct seal renews a proof that has not expired. A
missing or wrong one still counts as a sign of life, and the identity is then
checked by TCP. Tickets end with the session. A responder can derive each
`ticket_key` from the ticket and a secret, so that it need not keep any.

Repeat `PING` every two seconds, except to a verified LAN peer that keeps
announcing. Ping that one after 30 seconds, and every two seconds again
once its last `HELLO` is 4.5 seconds old, a `PING` is unanswered or its
identity is due for a recheck. A `HELLO` can be forged, so it MUST NOT keep
a peer more than 38 seconds past its last `PONG`.

`WANT` advertises the sender's current head. A peer with a newer head can
reply directly with `HAVE`. Use the topic and sealed head from [§4.1](#41-peering-and-aliases).
Announcements alone MUST NOT establish identity or change a trusted head.

Send `WANT` to multicast and to broadcast for a head that changed. Repeat
other heads about every two minutes, by turns on one of the two. Announce all
of them again, up to eight every two seconds, once at least half of the verified
peers are new, since the network may have been split. After an update that could
not be fetched, send the old head again when the next attempt is due.

If more than eight verified peers are present, a holder answers an old `WANT` with
probability `min(1, 8 · 4ʳ / peers)`. `r` is the number of times that the endpoint
asked about the topic before, each within 30 seconds of the last.

A peer behind NAT can reach others that cannot check its identity. Answer
every old `WANT` that arrives by unicast from an unverified endpoint, keep
nothing about it and ignore its other announcements. A `HAVE` has the same
form as the `WANT`, so forged senders gain nothing by it.

### 5.2. Unicast introductions

A seed listens on a configured UDP port other than 47474. A peer registers
from its unicast socket with a fresh random u64 nonce per destination.

```text
NOVA3 JOIN <session> <port> <nonce>
NOVA3 PEERS <session> <port> <nonce> [<contact> ...]
<contact> = <IPv4>:<udp-port>/<session>/<tcp-port>
```

The seed uses the source IP and UDP port from the datagram. Once that endpoint
has answered a `PING`, the seed replies from the same socket
with its own session and TCP port, the echoed nonce and up to eight other
contacts. Each of these has passed all checks in [§5.1](#51-lan-discovery-and-head-announcements).
The requester itself may be behind NAT, where the seed cannot check its identity.
Registrations and liveness observations must be less than eight seconds
old. Exclude the requester. LAN discovery alone does not register a peer.

Accept one reply from the configured endpoint within two seconds of `JOIN`.
Verify the seed and each contact independently. Ignore loopback and
link-local referrals unless the seed is in the corresponding address class.
Peers exchange `WANT` and data directly. Unicast-only discovery disables
the shared LAN listener, broadcasts and multicast, including `FIND`.

### 5.3. Object lookup

A peer seeking a known object MAY send `FIND` to the multicast group on
UDP 47474 with TTL 1. The response is unicast to the sender.

```text
NOVA3 FIND <session> <hex(partition)> <hex(nonce)> <hex(ciphertext)>
NOVA3 HERE <session> <port> <hex(tag)>
```

Use a fresh 24-byte nonce and `D("nova lan object lookup v1", V)` as the
XChaCha20-Poly1305 key. The 57-byte ciphertext includes the 16-byte tag.
Associated data is empty. The 41-byte plaintext is
`root ∥ BE64(offset) ∥ sample`. The offset is a multiple of 1 MiB or
2⁶⁴ − 1 for a whole object. The one-byte sample value is 12, 6 or 0.

A holder recognizing the partition selects itself independently with
probability 2⁻ˢ for sample value s. A selected holder computes the offer tag with its own session and port.

```text
tag = K(V, "nova offer v1" ∥ nonce ∥ BE64(session) ∥ BE16(port))
```

Match the tag to a pending request and verify the responding endpoint
as in [§5.1](#51-lan-discovery-and-head-announcements). A `HERE` message
cannot refer another endpoint. Verify the object independently.

### 5.4. Public internet discovery

Nova joins the [IPFS Amino DHT](https://specs.ipfs.tech/routing/kad-dht/)
as a client using `/ipfs/kad/1.0.0`. Provider records use the multihash
`0x1e 0x20 ∥ H(block)` from a raw CIDv1. Nova provides the following blocks
over [Bitswap 1.2](https://specs.ipfs.tech/bitswap-protocol/).

- The shared discovery block is the following UTF-8 text with an LF after
  each line, including the final line.

  ```text
  Nova public index discovery v2
  Transport: /nova/blocks/2.0.0
  Index: CIDv1 raw BLAKE3-256 of the signed genesis manifest
  Version: CIDv1 raw BLAKE3-256 of the signed version manifest
  ```

- Each public index provides its signed genesis and current signed version
  manifest, including the manifest type byte. Their hashes are the stable
  index ID and version ID. When these are equal there is one record.

Look up the shared block to find Nova peers, and the manifest blocks to
find providers. Dial candidates by libp2p peer ID. Use Identify to check
support for `/nova/blocks/2.0.0`. The authenticated Ed25519 public key MUST
match the server's key in the handshake. A DHT record alone proves
neither peer identity nor possession of a block.

Direct connections use TCP with Noise and Yamux or QUIC v1. Clients use
AutoNAT for reachability checks and can reserve Circuit Relay v2 slots.
Relayed connections use end-to-end Noise and Yamux. DCUtR coordinates a
direct dial over the relay. Continue over the circuit if the dial fails
and the relay allows it.

Open a bidirectional `/nova/blocks/2.0.0` stream for the handshake,
object requests and RPCs, including `Head` to check subscriptions.
These streams MUST serve only
the public store and MUST reject private session requests. Never publish
or look up data protected by a peering key on the public DHT. Disable the
public swarm in private-peers-only mode.

## 6. Peer connections

### 6.1. Encrypted handshake

Every native TCP connection or Nova stream starts with
`Noise_NN_25519_ChaChaPoly_BLAKE2s`. The prologue is the eight bytes
`"NOVAID03"` and both Noise payloads are empty. There is no unencrypted mode.

```text
Client → Server   "NOVAID03" ∥ first Noise message                    (40 bytes)
Server → Client   second Noise message                                (48 bytes)
```

All further bytes travel in transport frames, which are
`BE16(length) ∥ ciphertext`. Length includes the 16-byte authentication tag
and ranges from 17 to 65,535. Concatenate decrypted payloads into a byte
stream. Request boundaries are independent of frame boundaries. Close on an
empty transport payload or failed verification.

Both sides then prove their peer IDs. The server sends its proof first and
does not wait. The client verifies it before sending its own.

```text
proof           = BE64(session) ∥ public_key ∥ signature             (104 bytes)
signature input = role ∥ handshake_hash ∥ BE64(session) ∥ public_key
role            = "nova server v2" or "nova reader v2"
peer_id         = H(public_key)
```

`handshake_hash` is the 32-byte Noise handshake hash, so a proof is valid in
one connection only. Both sides MUST strictly verify the Ed25519 signature.
If a peer ID is already known for the endpoint, the client MUST require a match
on every connection. A client that is not on the network signs with a key made
for the connection and session zero. A server MUST close if the client's proof
is invalid. A probe may close after sending its proof. A data connection proceeds
to a request header ([§7](#7-object-transfer)).

### 6.2. Private sessions

Only the first request can select a private session. It replaces the session of
[§6.1](#61-encrypted-handshake) with `Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s`,
using `P` as the pre-shared key. The following exchanges have no length prefixes
of their own and travel in the transport frames of the first session.

1. The client sends a 48-byte header with a random 32-byte `client_random`
   in the key field, `start = 2⁶⁴ − 3` and `length = 0`.
2. The server sends a fresh 32-byte `server_random` even if it holds no
   peering keys. Both parties compute

   ```text
   prologue = "nova private session v2" ∥ handshake_hash
              ∥ client_random ∥ server_random
   hint     = K(D("nova private session hint v2", P), prologue)
   ```

   `handshake_hash` is the one of the first session.
3. The client sends `hint` followed by the 49-byte first Noise message.
   Its single payload byte selects data under `P` (0) or public data (1).
4. The server selects a matching key and verifies the message and scope.
   It sends the 48-byte second Noise message with an empty payload.

Both sides then use the frames of the private session alone. Its prologue binds
it to the peer IDs that were proved in the first session. Close on an unknown key
or invalid scope. The selected scope lasts for the entire connection.

### 6.3. Private peers only

In this mode a peer requires a private session for all data, including
public data under scope 1. It lists only peers that complete a session,
sends public head announcements only to those peers by unicast, and
disables public lookups, external providers and population estimates.
Discovery packets remain visible, and anyone who connects learns the peer ID.

## 7. Object transfer

Each 48-byte request header is `key ∥ BE64(start) ∥ codecs ∥ pace ∥ BE48(length)`,
with a 32-byte `key`. `codecs` and `pace` take one byte each and concern
[compression](#71-compression). Servers process requests in order, and a client
MAY send several before it reads the replies. Except for the session
upgrade, responses are `codec ∥ BE24(payload length) ∥ payload`. A zero payload
length means unavailable, refused or unsupported.

Let `M = 2⁶⁴ − 1`. Apply the first matching row.

| Condition | Key | Length field | Response payload |
| --- | --- | --- | --- |
| `start = M` | RPC token | Following request bytes | Procedure result ([§8](#8-remote-procedures)) |
| `start = M − 1` | Block address | Fragment offset | Raw fragment |
| `start = M − 2` | Client random | Zero | Private session exchange ([§6.2](#62-private-sessions)) |
| `start = M − 3` | Zero | Zero | `ticket ∥ ticket_key` ([§5.1](#51-lan-discovery-and-head-announcements)) |
| `start = M − 4` | Zero | Following request bytes | Several whole objects ([§7.2](#72-batches)) |
| `length = 0` | Object ID | Zero | `BE64(size)` followed by Bao data |
| Otherwise | File root | Requested byte count | Bao range data |

A server may close a connection to make room for a host that has fewer, or
when a reply moves at less than 8 KB/s. Clients can ask several peers for
different ranges at the same time and MUST verify each range by itself.

Whole objects are limited to 1 MiB. An empty object returns just the
eight-byte size. For a range, the start MUST be aligned to 1 KiB, length
MUST be 1–1,048,576 and the requested interval MUST lie inside the file.
Replicas use the 1 MiB alignment and final range length in [§3.1](#31-partition-keys).

Use the [Bao range encoding](https://docs.rs/bao-tree/0.16.1/bao_tree/io/sync/fn.encode_ranges_validated.html)
with 1 KiB BLAKE3 chunks grouped into 16 KiB blocks. Select chunks from
`floor(start / 1024)` up to but excluding `ceil((start + length) / 1024)`.
Traverse in pre-order. At each visited parent emit the left and right
32-byte chaining values, then visit the requested children left to right.
Emit a fully selected group as raw bytes. For a partial group, descend
to the requested chunks. The last chunk can be short.

The encoded proof and data are at most 1 MiB + 64 KiB. Verify against
the expected root, total size and requested interval before accepting a
range. Verify the complete root before delivering a file.

Block offsets are multiples of 1 MiB. A fragment contains exactly the lesser
of 1 MiB and the bytes remaining. Fragments have no independent proof.
Verify the entire block under [§11](#11-provider-blocks) before retaining or extracting bytes.
On verification failure discard the assembly and restart at offset zero.

### 7.1. Compression

In every request, `codecs` names the compression formats that the client can
unpack. Format *n* is bit *n* − 1. The server picks one of them or none for each
reply and names it in `codec`. A server MUST NOT use a format that the request does
not name, and either side can go without compression by leaving `codecs` or
`codec` at zero. An empty payload has codec 0. Ignore unknown bits in `codecs`. Close on an unknown `codec`.

| Codec | Payload |
| --- | --- |
| 0 | As described in this document |
| 1 | The same as one [Zstandard](https://www.rfc-editor.org/rfc/rfc8878.html) frame without a dictionary |

A frame MUST state its content size, and nothing may follow it. Refuse other payloads. The limits on the size of a reply apply both
to the payload and to what it unpacks to. Check the stated size before
allocating memory for it, and stop unpacking at the limit in any case. Verify
the unpacked bytes as if they had arrived that way. Compression changes neither
hashes nor partition keys, and nothing signed depends on it.

`pace` tells the server what a byte less is worth to this client. It is zero if
unknown, or `p` for `1000 × 2^(p / 8)` bytes per second. Nova measures the seconds per
byte that recent replies of at least 64 KiB took on the wire, and subtracts
twice the seconds per byte that it needs for unpacking. The clock starts at the first prefix,
and what had arrived by then does not count. Send the prefix in a transport frame
of its own, so that this works for short replies too. Nothing depends on an
accurate value.

The level is the server's choice. Nova compresses a reply of 1 KiB or more at level
3 or 1 when the time saved at the client's pace exceeds the time it takes here,
judged by the last replies from the same file. It leaves files alone that
do not shrink and tries them again after 16 replies. Copies kept for others
([§10](#10-preservation-groups)) are compressed once, at level 9, and sent as
they are to clients that accept codec 1.

### 7.2. Batches

For `start = M − 4`, append 1–512 object IDs of 32 bytes each to the header. `length`
is their size in bytes. Any other length closes the connection. The unpacked
reply has one item for each ID, in the same order.

```text
item = BE32(size) ∥ object      an object that the server has
       0xFFFFFFFF               one that it does not have, or that exceeds 1 MiB
```

The server ends the reply before an item that would take it beyond 1 MiB +
64 KiB, except that it always includes the first item. It MAY end it earlier.
Request the remaining objects again. The client MUST check `H(object)` for each one and
discard the whole reply if one is wrong or the last item is incomplete.

Batches carry records, tree nodes and small files, which would cost a
round trip each. Together they also compress far better. Nova requests objects of up to
256 KiB this way, in as many as four batches at a time.

## 8. Remote procedures

For `start = M`, append one DAG-CBOR request to the header. A request
length outside 1–16,384 closes the connection. Replies are limited to
16 KiB. Return a zero-length response for an unknown procedure or token,
an invalid request body or an unavailable result.

`Head` is the CBOR text string `"Head"`. Every other request is a
one-entry map from the case-sensitive procedure name to its argument map.
The header key and reply depend on the procedure.

| Procedure | Header key | Reply |
| --- | --- | --- |
| `Head` | `topic` from [§4.1](#41-peering-and-aliases) | `{seq: u64, sealed: text}` |
| `Population` | Register digest ([§12](#12-peer-population)) | Raw bytes |
| All others | `partition` from [§4.1](#41-peering-and-aliases) | `{positions: bytes, proof: hash, detail?: bytes}` |

A follower MAY answer `Head`. Validate its result exactly as a head
announcement. When following by permanent index ID, a reader can query
`Head` before fetching any directory. Verify that the candidate belongs
to the requested index, matches the advertised sequence and extends the
last accepted version (or genesis on first contact). Only the signed
manifests are needed to verify the chain. The reader can then fetch the
directory of the newest verified head it found.

For every version-scoped request, require
`proof = K(v, request_bytes)`, using the **raw version hash** and the exact
CBOR bytes after the header. The proof covers only the request. Treat all
claims about results and storage as advisory.

### 8.1. Arguments and results

Each row gives the fields of the argument map. `positions` and `digits`
are byte strings with strictly increasing, distinct values. Leaf positions
are zero-based indices into the authenticated leaf. `prefix` and `parent`
are text prefixes from [§3.2](#32-traversal-and-validation). The boolean
`content` selects the content tree when true and metadata when false.
`nonce` is a fresh random 16-byte string. `limit` is a u16 in the range 1–128.

| Procedure | Arguments | Returned positions | Detail |
| --- | --- | --- | --- |
| `Have` | `nonce, prefix, content` | Items held in the selected leaf | Absent |
| `Survey` | `nonce, prefix, content, holder` | As for `Have` | Optional copy counts |
| `Receipt` | `prefix, content, holder, positions` | Empty | Absent |
| `Assign` | `holder, content, depth` | Empty | Optional prefix digits |
| `Preserve` | `nonce, group` | Empty | 65-byte membership record ([§10](#10-preservation-groups)) |
| `Search` | `prefix, positions, query, limit` | Selected metadata positions | Absent |
| `Top` | `query, limit` | Empty | File IDs |
| `Group` | `parent, digits, query, limit` | Evaluated child digits | File IDs |

### 8.2. Inventory and placement

`Have` locates the leaf reached along the prefix. A branch at the end of
the prefix is insufficient. Return positions relative to the whole leaf.
`Survey` adds a holder pseudonym, the first 16 bytes of
`K(v, BE64(seed))` for a persistent per-index random u64 seed. A publisher
may return one byte per position counting recent reports from other
volunteers, excluding the requester and publisher.

A volunteer sends `Receipt` after verification and storage. Require the
leaf's exact prefix. A new report replaces the same holder's previous
positions for that version, tree and leaf. `Assign` requests a suggested
subtree at `depth` (u8, 1–6). The response gives one byte per digit, 0–15.
Publishers can expire reports and assignments. Nova uses 630 seconds.
An absent report gives no evidence of loss.

## 9. Search

### 9.1. Query encoding and comparison

```text
Query  = {words: [text], filters: [Filter], sort: text, descending: bool}
Filter = {field: text, op: Operator, value: Scalar}
```

`words` and `filters` together contain at most 32 terms. Words, field names
and the sort key occupy 1–128 bytes each. A Scalar is a tagged map.

| Tag | Value |
| --- | --- |
| `bool` | Boolean |
| `int`, `uint` | Signed or unsigned 64-bit integer |
| `float` | Finite binary64 number |
| `date` | Calendar date in `YYYY-MM-DD` form |
| `timestamp` | RFC 3339 in UTC with nine fractional digits and trailing `Z` |
| `text` | Lowercase Unicode text, at most 4,096 bytes |
| `iri` | Case-sensitive reference or prefix, 1–4,096 bytes |

An operator is one of the strings `prefix`, `contains`, `eq`, `lt`, `le`, `gt`, `ge`
or the map `{between: Scalar}`. For `between`, the filter value is the lower
bound. The upper bound must be comparable and at least as large. Include
both endpoints. `prefix` compares text prefixes and exact-spelling IRI prefixes and uses equality for other
kinds. `contains` finds the text anywhere in a value: in lowercase for text,
with exact spelling for an IRI. It uses equality for other kinds. A peer that does
not know an operator rejects the request, and the client then fetches the records
and evaluates them itself. Numeric comparisons MUST preserve integer precision.

All terms must match. To match words, lowercase the file name, a space and
the compact JSON representation of `fields`. For a folder append a space
and `words`. Split at non-alphanumeric
characters. Each lowercase word must prefix at least one token.

Filters on `id`, `name`, `size` and `added_at` use the file attributes.
For metadata, remove an optional `fields.` prefix, try the exact key, then
follow a dotted path. Traverse arrays recursively and ignore null values.
Any matching element satisfies a filter. Interpret date and timestamp
strings as such unless the schema declares `text` or `keyword`.

Sort by boolean, number, date, timestamp, text and IRI in ascending order.
Reverse the comparison for descending order. Use the least array value
ascending and the greatest descending. Missing and null values sort last
in either direction. Break ties by index name, index ID and file ID, in
ascending order.

### 9.2. Remote evaluation

- `Search` evaluates the requested subset of a single metadata leaf and
  returns its best matches in position order.
- `Top` evaluates the complete index at the requested version. A responder
  unable to evaluate that snapshot MUST decline.
- `Group` selects 2–16 child leaves using digits 0–15 under a `parent`
  prefix of at most 31 digits. Return only digits for leaves evaluated in
  full. Exclude a whole leaf if a manifest is missing, invalid or unreadable.
  Rank across the covered leaves.

Before sending `Top` or `Group`, Nova requests a fresh `Have` covering
the first leaf in full. For `Group`, require an ordered subset of the
requested digits that includes the first requested digit. Otherwise
continue with individual leaves.

Each response contains at most `limit` matches. For `Top` and `Group`,
`detail` concatenates distinct positive file IDs as BE64 values. A client
MUST verify returned positions or IDs against the requested scope, fetch
each candidate by its signed path, recheck the predicates and recompute
the ordering. Continue separately with uncovered leaves.

For pagination, merge candidates before applying the offset. A client can
request `offset + limit + 1` results per subset when this fits the wire limit.
An offset is meaningful only for the same version, query and coverage.
An exact ID predicate permits one metadata path and local evaluation.

A remote peer can omit matches, including all matches. A client MUST NOT
report verified completeness while any subset depends on remote evaluation
or remains unavailable. Locally verified paths can exclude entire subtrees
without examining their manifests.

## 10. Preservation groups

A preservation group coordinates replicas for one version. Members choose
a common name and target `T` (1–1,024), and each member supplies a failure
domain label. Nova suggests `T = 4`. Both labels occupy 1–64 UTF-8 bytes without control characters
or surrounding whitespace. An optional roster contains at most 1,024
distinct peer IDs and MUST include the local ID when nonempty.

### 10.1. Membership

Concatenate the sorted lowercase hexadecimal roster IDs without separators.
For an open group use an empty string. Let `name` be the group name bytes.

```text
scope  = K(v, "nova preservation group v1" ∥ BE16(T)
           ∥ u8(length(name)) ∥ name ∥ roster)
domain = K(scope, domain_label)
detail = domain ∥ flags ∥ fingerprint
```

Send `scope` as the 32-byte `group` argument of `Preserve`. Only a matching
member answers. `flags` is one byte. Bit 0 marks a *constrained* member,
after a failed pass or one limited by capacity. Bit 1 marks a *leaving* member
([§10.4](#104-announced-departure)). Ignore a reply with any other bit set.
For the fingerprint, sort the current members that are not leaving, including
self, by domain hash then peer ID. Concatenate the raw
64-byte pairs `domain ∥ peer_id` and apply `K(scope, pairs)`. Send `Z(32)`
until a view has been completed. Count each verified peer once and exclude
IDs outside a configured roster.

### 10.2. Placement and handoff

Every member attempts to keep all metadata. For content, leave out leaving
members, sort IDs within each domain, then sort domains by their first member ID. Let `d` be the
number of domains. Read the first two big-endian u32 values of the binary
partition key as `A` and `B`.

1. Start at `(A × T) mod d` when `d > T`, otherwise `A mod d`.
2. Visit domains cyclically. On round `r` starting at zero, choose member
   `(B + r) mod n` from a domain of size `n`. Skip it when `r ≥ n`.
3. Stop after selecting `T` members or exhausting the membership.

Check holdings with `Have`. If an assigned, constrained member lacks an
item, prefer spares in unrepresented domains and rank them by ascending
`K(peer_id, hex(item_key))`. Distinguish an unchecked position from an
observed gap.

An open group MUST retain current extra copies. With a roster, release an
extra copy only after observing the same plan again, with `T` distinct
domains, matching fingerprints and positive claims from all designated
replacements. Read and verify the complete range or block independently
from each replacement endpoint. A fallback source cannot satisfy this
check. A failed check retains the copy.

### 10.3. Repair

Probe the membership about once a minute, including while verifying stored
data. When the fingerprint changes, copy missing assigned items before
verifying anything already held. Copy items with at most one remaining
copy as soon as they are found, then the others by ascending number of copies.
Copies on leaving members do not count. Start over if the membership changes
again.

### 10.4. Announced departure

A member of a group with a roster SHOULD announce a planned departure by
setting the leaving flag, and continue to answer requests. Others place
and repair as if it were gone, and may copy from it. It releases content by the
handoff rules above, except that fewer than `T` domains may remain. Where a
designated member is constrained and lacks the item, the chosen spare must hold
it. The member can go once it retains no content after a pass without failures.
Clearing the flag cancels the departure.

## 11. Provider blocks

A provider block describes bytes verifiable independently of the adapter
used to retrieve them. Its address is the partition key in [§3.1](#31-partition-keys).

```text
Block = {algorithm: text, digest: bytes, size: u64}
```

`algorithm` contains 1–24 lowercase ASCII letters, digits or hyphens.
`digest` occupies 1–64 bytes. `size` ranges from 1 byte to 64 MiB. The
outer item supplies the native root `hint` and size `hint_size` (1–65,536)
of an opaque provider record. `ordinal` selects a unit at that provider.
Repeated addresses share one block record and its first hint. Publish
hints and verification objects as native ranges.

| Algorithm | Digest | Verification |
| --- | --- | --- |
| `blake3` | 32 bytes | BLAKE3 of the complete block |
| `sha1` | 20 bytes | SHA-1 of the complete block |
| `sha256-tree` | 33 bytes | Height byte followed by the SHA-256 tree root |

For `sha256-tree`, height `h` is 0–12 and length MUST NOT exceed
`16 KiB × 2^h`. Hash each successive 16 KiB leaf with SHA-256, using the
actual length of the last leaf. Fill missing leaf hashes through 2^h
leaves with `Z(32)`. A parent is SHA-256 of its left hash followed by its
right hash. At height zero the single leaf hash is the root.

A receiver MUST verify both length and digest before using a block.
An unknown algorithm prevents block verification. An unknown source tag
prevents use of that adapter. Neither prevents traversal of the index or
retrieval through another supported representation.

### 11.1. BitTorrent mapping

The optional BitTorrent adapter uses a tagged `Source` with tag `torrent`
or `torrent_v2`. Both have the following value map. The hint uses the tag
`torrent` for both versions.

```text
Source value = {file?: u64, infohash: bytes, trackers: [text],
                info_root: hash, info_size: u64}
Hint         = {torrent: {infohash: bytes, trackers: [text], private: bool,
                          unit: u64, total: u64}}
```

`file` is a zero-based file index. It is required for a single file and MUST
be absent for a folder, whose list gives the index of each file. Allow at most 64 tracker addresses of
at most 512 bytes each. `unit` is the piece length and `ordinal` is the
zero-based piece index. The verification object and each piece are limited
to 64 MiB. Check the verification object's size, BLAKE3 root and full
infohash before deriving file offsets and block descriptors. Reject padding
files and size mismatches. Verify complete pieces before extracting a file's
half-open byte interval. Check any native file root as well.

**Equivalent folders.** A torrent that holds a folder maps to one folder
entry named after the torrent. Remove empty and `.` path components, omit
padding files and reject repeated paths or `..`. A torrent of a single file
without a folder maps to a file entry. If a publisher also holds the files,
it can add their native roots to the list after checking every piece of the
torrent against them. The content tree then uses native ranges for those
files and also carries the verification object, so that either network can
supply them. A holder of the native files can serve the torrent's pieces.

**Version 1 and hybrid torrents** use `torrent` and the v1 layout in
[BEP 3](https://www.bittorrent.org/beps/bep_0003.html). The verification
object is the exact canonical bencoded `info` dictionary. Its SHA-1 digest
is the 20-byte infohash. Concatenate files in torrent order including
padding. `total` is the length of this stream. Require `ceil(total / unit)`
piece hashes. Publish a `sha1` block of the actual piece length for every
piece intersecting an indexed file, including pieces spanning file boundaries.

**Version 2 only** uses `torrent_v2` and the file tree in
[BEP 52](https://www.bittorrent.org/beps/bep_0052.html). The verification
object is a canonical bencoded dictionary containing only `info` and
`piece layers`. The 32-byte infohash is SHA-256 of the bencoded `info`
dictionary alone.

1. Traverse `file tree` depth first in raw byte key order, numbering all
   files including empty ones. `unit` is a power of two from 16 KiB to
   64 MiB. Each nonempty file starts at the next free piece boundary.
   Empty files have no root or pieces. Alignment gaps contribute no bytes
   to piece hashes. `total` ends at the last nonempty file in aligned space.
2. For one piece use `pieces root` and the smallest height covering the
   file. For multiple pieces require exactly `ceil(size / unit)` hashes
   in the layer keyed by the file root. Use height `log2(unit / 16 KiB)`
   for every piece, including a short final piece.
3. Fold the layer to the file root. Fill missing subtrees by folding zero
   leaf hashes to the piece height. Reject missing, unrelated or inconsistent
   layers. Emit one `sha256-tree` block per piece at its actual length.

Keep the full v2 infohash in the hint. Use its first 20 bytes for tracker,
DHT and peer-wire routing. The Nova v2 adapter requests up to 16 KiB per
transfer fragment and does not seed v2-only torrents.

### 11.2. Verified Usenet mirrors

The optional `usenet` source carries a nonempty array of article maps and
optionally a BitTorrent source value as defined in §11.1. The nested
infohash length selects v1 or hybrid (20 bytes) or v2 only (32 bytes).

```text
Source value = {maps: [Map], torrent?: TorrentSource}
Map          = {file: hash, root: hash, size: u64}
```

`file` is the native BLAKE3 root of the complete decoded file. A single
file MUST have that root. A folder member can use only maps matching
its native root. A member without a root can still use the torrent.
Each map addresses a native object of 1 byte to 64 MiB by `root` and
`size`. Publish its ranges and those of any torrent verification object
alongside the native content. Servers and credentials are local settings.

The map concatenates records in decoded file order. Each record has a
four-byte big-endian decoded length (1 byte to 16 MiB), a 32-byte BLAKE3
digest of the decoded article, a one-byte ID length and that many message
ID bytes. IDs contain 1–250 printable non-space ASCII characters, include
`@`, and exclude angle brackets. The lengths MUST sum to the file size.
The first offset is zero. Each successive offset adds the previous length.

Before attaching a map, a publisher MUST verify all bytes against an
independent file root or a complete set of torrent pieces covering the
file. An NZB, yEnc CRC or digest computed from the posting alone is
insufficient. Receivers MUST verify the map object, article lengths,
decoded offsets and article digests, then check the complete file length
and native root before admitting reconstructed data to native storage.
Incomplete article staging cannot serve as a native range proof.

### 11.3. Exact file mirrors

The public `mirrors` source extends §11.2 with a nonempty ordered list of
exact file locators. Use the existing `usenet` tag when only article maps
and an optional torrent are present. A torrent alone uses §11.1.

```text
Source value = {maps: [Map], links: [FileLink], torrent?: TorrentSource}
FileLink     = {uri: text, file: hash}
```

`maps` may be empty. Every link binds its locator to the native BLAKE3
root in `file`. For a single file all these roots MUST equal the entry root.
For folders only links matching the requested member root apply. A member
without a root cannot use a link. Preserve the native file ranges, article
maps and torrent verification objects as in §11.2.

Locators are at most 4,096 UTF-8 bytes. Supported forms are a direct
HTTP(S) file URL, `ipfs://CID` (raw or DAG-PB), a plain ED2K file link,
`urn:tree:tiger:TTH`, `slsk://USER/REMOTE_PATH` and `urn:sha1:HASH`.
TTH and SHA-1 are unpadded uppercase base32. ED2K uses a decimal length
and hexadecimal 16-byte digest. Wildcards, queries, fragments, control
characters and directory listings are excluded. The Gnutella2 adapter
constructs the exact `/uri-res/N2R?urn:sha1:HASH` request locally. Client
addresses, credentials, queue directories and source peer configuration
are outside the signed manifest.

A bridge MUST only request an identified file or locate providers for
that exact identifier. It MUST NOT expose external search, browsing or
arbitrary client commands. A publisher MUST verify the entire payload
against an independent native root or complete verified torrent pieces
before attaching the link. On retrieval, check the exact length and native
root before serving or storing the result as native data. A client queue
receipt is never a proof. A disabled bridge cannot supply bytes. Independent
native retrieval remains available to readers without the adapter.

## 12. Peer population

`Population` takes `{epoch: u64}`, where `epoch = floor(Unix seconds / 240)`.
Start each epoch with 1,024 zero registers. For the local ID and every
directly verified peer ID, compute

```text
digest = H("nova population v1" ∥ BE64(epoch) ∥ peer_id)
```

Interpret the first eight bytes as a big-endian u64. The low ten bits
select the register. The rank is one plus the count of leading zeros
among the upper 54 bits. Retain the maximum rank in each register.

The request header key is `H` of the 1,024 unpacked one-byte registers
in index order. Replies use the ordinary length prefix.

| Payload length | Meaning |
| --- | --- |
| 0 | Disabled or different epoch |
| 1 | ASCII `=` for equal register digests |
| 768 | Four six-bit ranks per three bytes, most significant bits first |

Reject other encodings and ranks above 55. Merge by register-wise maximum
only within the current epoch. Discard replies crossing an epoch boundary.
Nova estimates the population using HyperLogLog with linear counting for
small populations. The estimate is informational and MUST NOT authorize
placement or deletion.

## 13. Security considerations

**Trust and integrity.** Verify a new publisher's key through a trusted
channel. A valid signature identifies a signing key. It cannot establish
the publisher's identity, ensure availability or guarantee a single history.
The handshake encrypts all requests and replies with temporary keys, so a peer
key that leaks later does not reveal recorded traffic. It proves possession of
both peer keys. An endpoint without a known peer ID can still be anyone. Validate
signed objects and proofs independently of discovery and inventory.

**Key handling.** Invites convey bearer secrets. The checksum detects
transcription errors and provides no authentication. Anyone holding a
peering key can establish a session.
Changing a peering or encryption key requires a new index. Previously distributed copies
remain accessible to holders of the original keys.

**Information disclosure.** Deterministic encryption preserves equality
under the same key. Storage peers can observe the index name, signing keys, roles, file
IDs, addition times, counts, sizes and changes between versions. Discovery
can reveal addresses, timing and repeated topics. LAN head announcements are
not encrypted, and servers learn the peer ID of each reader. A seed sees registrations
and can direct probes to other addresses. Use network access controls to
restrict reachability. Unicast discovery alone provides no isolation.

**Untrusted peers.** One operator can create multiple identities, falsify
inventory and population summaries, or relay reads. Group labels and
failure domains are operator claims. Bound concurrent connections,
outstanding challenges and work per request. Validate sizes before
allocating memory. A block address inherits the security properties of its
underlying digest. The `sha1` verifier is for BitTorrent v1 compatibility.

**Compression.** A small payload can claim to unpack to a very large one.
Enforce the limits of [§7.1](#71-compression) on the result. The length of a compressed
reply says something about its contents to an observer who cannot decrypt it, beyond what
the known size of a file does. Peers that mind can leave `codecs` at zero.
Contents under an encryption key do not shrink, because they are encrypted before they are
split into ranges.

## 14. References

### 14.1. Encoding and transport

- [RFC 8949. Concise Binary Object Representation](https://www.rfc-editor.org/rfc/rfc8949.html)
  and the [DAG-CBOR specification](https://ipld.io/specs/codecs/dag-cbor/spec/)
- [RFC 3339. Date and Time on the Internet](https://www.rfc-editor.org/rfc/rfc3339.html)
- [BLAKE3 specification](https://github.com/BLAKE3-team/BLAKE3-specs)
  and [Bao tree range encoding](https://docs.rs/bao-tree/0.16.1/bao_tree/)
- [RFC 8032. Edwards-Curve Digital Signature Algorithm](https://www.rfc-editor.org/rfc/rfc8032.html)
- [Noise Protocol Framework](https://noiseprotocol.org/noise.html)
- [RFC 8878. Zstandard Compression](https://www.rfc-editor.org/rfc/rfc8878.html)
- [XChaCha, expired Internet-Draft 03](https://datatracker.ietf.org/doc/html/draft-irtf-cfrg-xchacha-03)

### 14.2. BitTorrent adapter

- [BEP 3. The BitTorrent Protocol Specification](https://www.bittorrent.org/beps/bep_0003.html)
- [BEP 5. DHT Protocol](https://www.bittorrent.org/beps/bep_0005.html)
- [BEP 52. The BitTorrent Protocol Specification v2, draft](https://www.bittorrent.org/beps/bep_0052.html)

## Appendix A. Encoding examples

The first examples omit transport headers. Whitespace between hexadecimal
bytes has no significance.

```text
Empty leaf                 {"leaf": []}
CBOR                       a1646c65616680
BLAKE3                     7dd67c45f48f02ea6204f106047984f4
                           b686f1a808e4b4e5d845150719d71237

Default configuration      {"depth":1,"schema":{},"semantics":{"about":{},
                            "class":"","source":null,"properties":{}}}
CBOR                       a36564657074680166736368656d61a0
                           6973656d616e74696373a46561626f75
                           74a065636c6173736066736f75726365
                           f66a70726f70657274696573a0
BLAKE3                     fce34bde629a92b8ec6c8625871dacfc
                           62ecbe8ff4624fe407356257a761f3ac

Metadata key for ID 1      44f868fd5ecf21b73a48b4a6019f81f2
                           d1ba34c2abf55107ceff2f2c8c7e9435

Length field of a request for 1 MiB that accepts codec 1
at 6.3 MB/s                0165000000100000

Head request               6448656164

Have request               a16448617665a3656e6f6e6365500001
                           02030405060708090a0b0c0d0e0f6670
                           72656669786067636f6e74656e74f4
```

The 47-byte `Have` request selects metadata with the empty prefix and
nonce bytes `00` through `0f` in order. The header carries the partition
token, `BE64(2⁶⁴ − 1)` and `BE64(47)`.

For the invite checksum alone, use a version of 32 zero bytes and a peering
key of 32 bytes each equal to `0x11`. The body consists of 64 zeros,
`-p` and 64 ones. The expected checksum is `e09d472a`.

For a complete exchange, request the empty leaf above after the
handshake. These are the bytes inside the transport frames. The 48-byte header contains the leaf hash and two zero integers.
The reply consists of codec 0, a three-byte payload length (15), an eight-byte
object size (7) and the leaf itself. A single chunk needs no sibling hashes.

```text
Client → Server   7dd67c45f48f02ea6204f106047984f4
                  b686f1a808e4b4e5d845150719d71237
                  00000000000000000000000000000000

Server → Client   0000000f 0000000000000007 a1646c65616680
```
