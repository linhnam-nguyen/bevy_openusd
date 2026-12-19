# Raster section-cap qualification

This fixture contains a closed cube, a closed hollow tube, open and nonmanifold
meshes, a reflected cube and overlapping independent cubes. It is not authored
project content. Use a single shaded raster camera with MSAA off and no depth
or deferred prepass. Set `NEMETON_QUALIFY_SECTION_CAPS=1` before launching the
renderer. Crop through the middle along the tube axis (stage Z, converted by the
existing stage/world convention). Inspect the cut from the removed side.

Expected: filled solid and reflected sections, clear hole in the tube, no cap
on the open/nonmanifold meshes; overlapping objects do not share stencil counts.
Test crop and object section independently and together, orbit, camera depth,
uncrop, material restoration and independent session replacement. Compare with
trial disabled. Record rendered captures and GPU validation errors. The trial
rejects raw point picking while clipping is active. No cap shadow/prepass,
MSAA, transparent, packed or Solari qualification is implied. Do not advertise
support on the basis of this fixture alone.

Revision notes: only unique direct prim mesh occurrences with one connected,
locally manifold and conservatively separated shell are admitted. Ambiguous
nested or disconnected shells, material-part/proxy routes and geometric
crossings are rejected. During the trial geometry hits are unavailable while
clipping is active, but camera/view observation and crop/Uncrop actions remain
available. Provisional additive rectangles are rejected during clipping even
with caps disabled. Do not remove the 255-triangle proof or 256-job budget
until the restricted path has rendered correctly on the actual device.

## Moving occurrence and frame consistency

Use the actual native and WebRTC presentation schedules, not a standalone
classification test. With the fixture loaded, move a closed occurrence and
its parent across each crop/section boundary in both directions. Include
inside-to-outside and outside-to-inside transitions in one frame, a shared
mesh mutation, and a view change during manipulation. Capture consecutive
frames and the existing clipping/pick revision, propagated world transform,
material route, render-layer mask and cap admission for the same occurrence.
With the trial disabled, check ordinary visible hits; with it enabled, verify
raw hits are unavailable and crop/Uncrop remain operable. Reject stale masks,
wrong material routes, incompatible revisions or a one-frame ghost/hole.
If inconsistent, reconcile the presentation owner and its selection,
transform, visibility and extraction dependencies before qualifying the trial.
