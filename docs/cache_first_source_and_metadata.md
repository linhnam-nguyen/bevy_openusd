# Cache-first USD sources and provisional metadata

## Ownership

The logical resolver identity and canonical save destination never change. The
resolver still captures and validates the original source closure, and both
native stages consume its shared immutable buffers through independent layer
registries. Clean Git Project activation may substitute private sealed copies of
non-root, project-local USDC dependency bytes; text, root, external, package
relative, dirty worktrees, unsupported platform and failed mapping inputs retain owned buffers.
The original working-tree files are never mapped, including files with edits.
Any authored layer revision continues to use owned bytes. Save, gix status,
stage and commit operate on the original canonical paths only.

Linux uses a kernel-sealed memfd (write/grow/shrink/seal). Windows selects a
fixed local drive from the canonical temporary-directory location, resolves its
volume-GUID root with a metadata-only fully shared handle, and closes that
handle before allocating backing. Only a fresh direct child directory of the
stable root is guarded against rename/replacement; shared ancestor directories
are never held with restrictive sharing. The private file uses a protected
OWNER RIGHTS DACL, exclusive writer admission, and matching writer/reader file
identities. The directory is checked for reparse points again after the
protected file is admitted. NTFS prohibits setting a reparse point on a
nonempty directory; the held file cannot be deleted while opening the native
mapping. This keeps unrelated atomic save/export/rename operations outside the
private namespace. A volume that disallows creation of a private root child,
NTFS protection, stable identity or cleanup is unsupported and retains owned
bytes; no privilege escalation or ACL change to the volume is attempted.
Privileged administrators, backup/restore privilege, raw device writers,
volume management and hostile filesystem implementations are outside the
process storage trust boundary.
The mapping is admitted only after successful native mapping and unlinking;
if any platform condition, file creation, protection or deletion fails, the
ordinary owned buffer remains. No existing file is rewritten for mapping.
The process keeps a bounded content-addressed map registry (2 GiB and 2048
objects). No eviction/reuse of a live backing, no new project files, no new
mesh codecs, no persistent disk cache service. This is native read mapping,
not a claim that the initial captured-byte copy eliminates source reading.

## Metadata

Scene warming serializes a semantic snapshot from the same existing extractor
and source stage under the Scene generation publication lock. An optional
`*.bim.json` sidecar is qualified by full existing Scene revision identity,
index digest, generation, semantic config hash, schema version and payload
checksum. It is not a second authority or remote database. Missing, stale,
unsupported or corrupt metadata falls back to canonical extraction. The
original mesh-cache eligibility and persistent codecs remain unchanged.

A current Scene descriptor may reserve a generation-scoped
`CandidateReadModel` independently of visual preview admission. Successful
warm/cold previews keep their existing presentation gate. With or without
a geometry cache, when neither preview is available the existing next-update
canonical continuation uses the fresh-install route without a render gate.
The preparation worker sends the target before preparing either optional
metadata component. The normal continuation can run while this work is
outstanding. The owning world captures the existing canonical semantic
configuration when it queues the request (default only if the resource is
absent). The worker uses that same configuration for the BIM sidecar hash and
read index. Component qualification precedes source-proof construction: a
result with neither usable hierarchy nor compatible BIM returns immediately,
without opening its optional source.

The preparation worker opens a sealed source only for usable metadata and
matches the full Scene cache revision and managed source digest, including
the composition, schema and projection configuration. It drops the USD
stage before sending the result, keeping shared immutable physical source
buffers and the captured resolver decisions. Before publishing, the main
world rechecks the existing managed target digest, the canonical entry
binding and exact live bytes for every physical file. The outer archive
covers package entries. It replays observed resolver paths, including
unsuccessful probes, identifier decisions and Windows short-path aliases.
These checks use file I/O and path resolution without opening or composing
an optional USD stage. The digest uses a read-only canonical manifest that
is checked before and after source validation. Missing or unsettled storage
leaves metadata unavailable and never enters migration or recovery from
optional admission. These checks validate the observed live filesystem during
admission and do not lease it from subsequent external edits.

Admission checks the session, full activation command, generation, target,
pending read plane, descriptor, intent and cache invalidation state.
Before filesystem validation, reconcile the detached BIM component against
the current semantic configuration. A mismatch removes only BIM, preserving
independently qualified hierarchy. If neither component remains usable, keep
the pending plane and continue canonical activation without validating the
optional source. A prepared result must still have a usable component when
installed. Descriptor currency and request authority are checked again after
filesystem validation. Unreadable, incomplete, ambiguous, changed or retired
inputs leave optional metadata unavailable. A pending plane with no ready
component cannot seed canonical semantics or replace canonical selection.
Canonical reconciliation compares the actual opened source before reusing
candidate metadata. Snapshot, page, search and selection queries use the candidate
while it is presented. Cached BIM properties are read-only. The previous
stage and semantic resources remain intact for rollback. Mutation commands
and provenance requiring canonical history are not accepted through this
provisional read plane. Canonical activation retires the candidate, reconciles
selection against actual logical anchors, and publishes canonical state;
rollback and supersession remove the matching candidate, never a newer one.
Normal canonical sync, validation, authoring, camera/geometry pipeline and
source invalidation remain authoritative.

The cached semantic component covers the current canonical extractor's
supported semantic properties. This does not invent new point-instance or
proxy BIM capabilities beyond the canonical extractor. A config mismatch
cannot produce a ready BIM component. If no valid component is available,
canonical queries remain the fallback. Native and remote hosts must use the
same publication and query contract; no separate UI or client-side USD
traversal is introduced.

The production-flow regression queues the target and optional result before
one dispatcher invocation, exercises metadata-only and geometry-cache
continuations, rejects changed transitive input and superseded results, and
verifies canonical continuation and retirement when metadata is absent.
The resolver regression retargets a directory alias between two fully
captured destinations and verifies that the detached proof becomes invalid.
