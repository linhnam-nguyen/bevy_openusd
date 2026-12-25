# Source Export Identity Audit

This document records the observed OpenUSD output structure, authored metadata
schemas, identity uniqueness and persistence evidence, profile design contracts,
and unverified coverage gaps across real Revit-to-USD export variants. All
private corpus identifiers, project titles, client names, author names, and
workstation usernames are omitted; only schema names, attribute spellings, USD
types, aggregate counts, structural patterns, and synthetic placeholder examples
are recorded.

## 1. Observed Exporter Variant Inventory

Three distinct Revit-to-USD exporter families were inspected directly through
the vendored OpenUSD layer and stage reader (`openusd 0.9.0`).

| Dimension | HOOPS CAD Converter | Modern Revit Omniverse Plugin | Legacy Omniverse Revit Connector |
| --- | --- | --- | --- |
| Observed `customLayerData.creator` | `"hoops_cad_converter 11.3.0+v11-3-0.4543.fbf7d035.gl"` | `"Revit 2024 via RevitOmniPlugin 203.0"` | Absent (only `renderSettings` dictionary present) |
| Packaging & layer format | Self-contained `.usdz` archive (single embedded layer) | Binary `.usdc` + sibling `Looks.usdc` + `Looks/` textures | Multi-file `.usd` directory tree with wrapper stage + `.Revit.usd` + `.mdl` |
| `upAxis` | `"Z"` | `"Z"` | `"Z"` (empty stub layer observed with `"Y"`) |
| `metersPerUnit` | `0.001` (millimetres) | `1.0` (metres) | `0.01` (centimetres) |
| `kilogramsPerUnit` / time codes | `kilogramsPerUnit = 1.0`; no time codes | Absent | `startTimeCode = 0.0`, `endTimeCode = 384.0` |
| Inspected corpus scale | 900 identified elements across 27 Revit categories (2,529 prims, 59,919 attributes) | Paired exports: 18 BIM elements (`V1`) and 23 BIM elements (`V2`) across 6 categories | 58 prims, 172 attributes, 0 BIM identity attributes |
| USD `instanceable` / `Prototypes` | 0 `instanceable`, 0 `references`, 0 `payloads` | Loadable families & Levels use `instanceable = true` + internal references into `/<Project>/Prototypes/.../Instance`; system families inline `Mesh` children | 9 `instanceable = true` windows reference `/World/<Project>/Geometry/FamilyData/Fen` (typed as `Shader`, not geometry) |
| Authored `customData` dicts | 0 | 0 | 3 specs with `{"Revit": {"materialClass": "<string>"}}` |
| Primary persistent instance ID | `omni:hoops:metadata:UNIQUE_ID` (900/900 unique) | `BIM:Instance:IfcGUID` (18/18 & 23/23 unique; `UniqueId` absent) | None (unqualified; generic fallback required) |
| Derived Revit type key | `omni:hoops:metadata:tn__IFCParameters_mD:tn__TypeIfcGUID_lB` | `BIM:Type:tn__TypeIfcGUID_lB` | None |

### 1.1 Hierarchy & Composition Conventions

- **HOOPS CAD Converter (`hoops_cad_converter 11.3.0`):**
  - Root `Xform` (`kind = "assembly"`) owns a `Looks` (`Scope`) sibling and a
    structural IFC-style containment chain:
    `/<Root>/<Site> (group, TYPE="IFCSITE")/<Building> (group, TYPE="IFCBUILDING")/<Level> (group, TYPE="IFCBUILDINGSTOREY")/<Category>/<Family>/<Instance> (Xform, kind="component")`.
  - Every `Level` (`IFCBUILDINGSTOREY`) carries its own `UNIQUE_ID`, so 896 of
    the 900 `UNIQUE_ID` elements are nested descendants beneath one of the 4
    `Levels` prims (depth 7 for standard elements; depth 8 for `Top Rails`
    grouped under `Railings/tn__TopRails_h8/Railing/<Instance>`).
  - No non-Level `UNIQUE_ID` prim is an ancestor of another `UNIQUE_ID` prim in
    the inspected export.
  - Geometry sits directly under each instance `Xform` as 0, 1, or multiple
    child `Mesh` prims (1,418 meshes total, plus 10 face-level `GeomSubset`
    prims with `familyName = "materialBind"` and `elementType = "face"`).

- **Modern Revit Omniverse Plugin (`RevitOmniPlugin 203.0`):**
  - Root `Xform` (`kind = "assembly"`) prepends an external reference to
    `./Looks.usdc` (or `Looks.usdc` depending on export options) and separates
    the scene into `/<Project>/Cameras`, `/<Project>/Instances`, and
    `/<Project>/Prototypes`.
  - BIM instances live under
    `/<Project>/Instances/<Category>/<Family>/<Type>/<ElementId_prim>` as
    `Xform` prims (`kind = "component"`, `displayName` set to the element ID)
    carrying all `BIM:Instance:*` and `BIM:Type:*` attributes.
  - **USD prototypes are distinct from Revit types:**
    - Loadable families (`Portes`, `Fenêtres`) and `Niveaux` are authored with
      `instanceable = true` and an internal same-layer reference
      (`asset_path = ""`, `prim_path = "/<Project>/Prototypes/<Category>/<Family>/<Type>_0_<hash>/Instance"`).
      Prototype prims carry render geometry and prototype-local `Looks` shaders,
      with **zero** `BIM:*` attributes.
    - System families (`Murs`, `Sols`, `Toits`) are **not** `instanceable` and
      carry direct child `Mesh` prims (for example, 1 `Mesh` per wall and 2
      direct child `Mesh` prims on a multi-layer concrete floor slab), yet all
      wall instances share the exact same `BIM:Type:tn__TypeIfcGUID_lB` and
      `BIM:Type:Name`.
    - Consequently, USD `instanceable` prototype identity cannot be equated to
      Revit type identity: system families share Revit types without any USD
      prototype, while exporter-numbered prototype buckets (`<Type>_0_<hash>`)
      are purely geometric instancing targets.

- **Legacy Omniverse Revit Connector:**
  - Hierarchy splits into `/Environment/sky` and
    `/World/<Project>/{Cameras,Geometry,Looks}` with `Geometry/<Category>/<Family>/<Type>/<Category>_<Digits>`.
  - Numeric prim-name suffixes (such as `Walls_150637` or `Levels_5913`) are
    unverified path tokens rather than authored identity attributes and must
    never be promoted into persistent engineering IDs.

### 1.2 External Asset & Sublayer Hazards

- **Hardcoded absolute local sublayer path:** The inspected legacy connector
  wrapper stage (`002.project.usd`) authors a machine-specific Windows absolute
  path in `subLayers` (pattern:
  `C:/Users/<user>/.../002/ProjectFiles/<Project>/<Project>.Revit.usd`). Such
  sublayers are non-portable across machines and worktrees and fail closed
  under confined dependency closure validation.
- **Remote HTTPS S3 asset URLs:** The inspected legacy `.Revit.usd` layer
  embeds remote Amazon S3 references on `/Environment/sky`
  (`https://omniverse-content-production.s3-us-west-2.amazonaws.com/.../CloudySky.usd`)
  and shader `info:mdl:sourceAsset` (`.../Paint_Satin.mdl`), violating
  offline-first self-contained import requirements.
- **Relative sibling material reference variance:** Across exports of the same
  model by `RevitOmniPlugin 203.0`, the root material reference appeared as
  both `"./Looks.usdc"` and `"Looks.usdc"`, and prototype shaders reference
  built-in Omniverse MDL identifiers (`"OmniPBR.mdl"`, `"OmniGlass.mdl"`).
  Import localization must treat unresolved remote URLs and non-portable
  absolute paths explicitly rather than silently discarding them.

## 2. Confirmed vs. Unknown Attribute & Type Mapping

### 2.1 Confirmed Attributes & Structural Observations

| Exporter | Exact Authored Attribute / Field | USD Type | Observed Presence | Role & Stability Verdict |
| --- | --- | --- | --- | --- |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:UNIQUE_ID` | `string` | 900 / 900 BIM prims (100%) | **Confirmed primary instance ID.** Opaque Revit `UniqueId` (`<episode-guid>-<hex-id>`). 900/900 unique; never parse prefix as document ID (80 distinct episode prefixes in one model). |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:tn__IFCParameters_mD:IfcGUID` | `string` | 900 / 900 BIM prims (100%) | **Secondary / collision-prone.** 22-char IFC GUID; 891 distinct values with 9 non-empty duplicate pairs across distinct `UNIQUE_ID`s. Never prefer over `UNIQUE_ID`. |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:tn__IFCParameters_mD:tn__TypeIfcGUID_lB` | `string` | 900 / 900 BIM prims (100%) | **Confirmed derived type key.** 108 distinct non-empty values; 70 shared across multiple instances (up to 162 instances); 0 cross-category collisions. |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:Other:Category` | `string` | 900 / 900 BIM prims (100%) | **Confirmed classification.** English built-in Revit category names across 27 observed categories. |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:Other:tn__FamilyName_mA` | `string` | 900 / 900 BIM prims (100%) | **Confirmed family display name.** |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:Other:tn__FamilyandType_pDA` | `string` | 900 / 900 BIM prims (100%) | **Confirmed combined family + type label.** |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:tn__IdentityData_qC:tn__TypeName_i8` | `string` | 900 / 900 BIM prims (100%) | **Confirmed type display name.** |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:Other:tn__HostId_g6` | `string` | 5 / 900 BIM prims (hosted doors) | **Optional host reference.** Numeric Revit element ID string of host wall. |
| HOOPS CAD `11.3.0` | `omni:hoops:metadata:TYPE` | `string` | 6 structural prims | Structural wrapper marker: `IFCSITE` (1), `IFCBUILDING` (1), `IFCBUILDINGSTOREY` (4, co-located with `Levels` `UNIQUE_ID`). |
| HOOPS CAD `11.3.0` | Typed parameter groups (`Dimensions:*`, `Constraints:*`, `Construction:*`, `Mechanical:*`, `Structural:*`, etc.) | `double`, `int`, `string` | 612 distinct attribute names across corpus | Preserves native scalar USD types (`double`/`int`/`string`); mixes English built-in names with project-defined and localized French parameter names. |
| `RevitOmniPlugin 203.0` | `BIM:Instance:IfcGUID` | `string` | 18 / 18 (`V1`), 23 / 23 (`V2`) (100%) | **Confirmed primary instance ID for this plugin.** 100% unique and 100% persistent across `V1 -> V2` (required because `UniqueId` is not exported). |
| `RevitOmniPlugin 203.0` | `BIM:Instance:ElementId` | `string` | 18 / 18 (`V1`), 23 / 23 (`V2`) (100%) | **Display-only identifier.** Numeric Revit `ElementId` serialized as string; unique within one standalone export, but not globally stable across workshared/linked models. |
| `RevitOmniPlugin 203.0` | `BIM:Type:tn__TypeIfcGUID_lB` | `string` | 18 / 18 (`V1`), 23 / 23 (`V2`) (100%) | **Confirmed derived type key.** 6 distinct values shared across both instanced and non-instanced instances; 100% persistent across `V1 -> V2`. |
| `RevitOmniPlugin 203.0` | `BIM:Instance:Category` | `string` | 18 / 18 (`V1`), 23 / 23 (`V2`) (100%) | **Confirmed classification (locale-dependent).** Exported in Revit UI language (e.g., French `"Murs"`, `"Portes"`, `"Fenêtres"`, `"Sols"`, `"Toits"`, `"Niveaux"`). |
| `RevitOmniPlugin 203.0` | `BIM:Type:Name` | `string` | 18 / 18 (`V1`), 23 / 23 (`V2`) (100%) | **Confirmed type display name.** |
| `RevitOmniPlugin 203.0` | Remaining `BIM:Instance:*` & `BIM:Type:*` properties | `string` (all) | 188 distinct attribute names (`V1` & `V2`) | **All values serialized as `string`**, frequently embedding localized unit text and non-breaking spaces (e.g., `"22 m²"`, `"4.47 m³"`, `"304.14 kJ/(m²·K)"`), plus French-localized parameter names (`Longueur`, `Surface`, `Volume`, `tn__Primtre_Vx0A`). |
| Legacy Connector | `customData["Revit"]["materialClass"]` | `string` (in dict) | 3 material/mesh specs | Material classification hint only; **zero** instance, type, or document identity attributes exist. |

### 2.2 OpenUSD `tn__` Identifier Mangling & Locale Sensitivity

- Both `hoops_cad_converter 11.3.0` and `RevitOmniPlugin 203.0` apply OpenUSD
  transcoding (`tn__<ascii>_<encoded-suffix>`) whenever a Revit parameter group,
  parameter name, or prim name contains spaces, punctuation, or non-ASCII
  characters.
  - Because the Revit IFC parameter name `"Type IfcGUID"` contains a space,
    both exporters independently mangle it to the exact token
    `tn__TypeIfcGUID_lB`.
  - HOOPS CAD mangles parameter groups containing spaces (such as
    `tn__IFCParameters_mD`, `tn__IdentityData_qC`) and English parameter names
    containing spaces (`tn__FamilyName_mA`, `tn__TypeName_i8`, `tn__HostId_g6`).
  - `RevitOmniPlugin 203.0` exports non-ID parameter names in the active Revit
    UI locale (French in the inspected exports), producing locale-specific
    mangled names such as `BIM:Instance:tn__Elvation_rZ1` and
    `BIM:Instance:tn__Primtre_Vx0A`. Only the unmangled/locale-invariant tokens
    (`BIM:Instance:IfcGUID`, `BIM:Instance:ElementId`, `BIM:Instance:Category`,
    `BIM:Type:Name`, and `BIM:Type:tn__TypeIfcGUID_lB`) are safe for profile
    selectors unless locale-specific tables are explicitly verified.
  - Note also an observed `RevitOmniPlugin 203.0` value quirk: certain
    reference-typed Revit parameters (such as `BIM:Instance:Niveau` on doors
    and windows) serialized the element's own type label rather than the host
    level name. Downstream consumers must not infer structural parentage from
    unverified text parameters.

### 2.3 Structural Edge Cases Confirmed by Real Exports

- **Nested `UNIQUE_ID` parents:** In HOOPS CAD, every `Level`
  (`IFCBUILDINGSTOREY`) carries `UNIQUE_ID` and contains all 896 building
  elements on that floor beneath it in the prim hierarchy. Engineering boundary
  resolution must therefore allow an identified parent (`Levels`) to have
  identified descendants rather than stopping traversal at the first
  `UNIQUE_ID` prim.
- **Multi-mesh single instances:**
  - In HOOPS CAD, 177 of 900 `UNIQUE_ID` prims own more than 1 direct `Mesh`
    child (up to 17 meshes on `Structural Stiffeners`, 16 on `Railings` and
    `Specialty Equipment`, 14 on `Electrical Equipment` and `Security Devices`,
    13 on `Doors`, 12 on `Furniture Systems` and `Generic Models`, 3 on
    `Duct Fittings`, `Pipe Accessories`, and `Stairs`).
  - In `RevitOmniPlugin 203.0`, the `Sols` (floor slab) instance owns 2 direct
    `Mesh` children (`Mesh_1250`, `Mesh_1257`), and instanced doors/windows own
    multiple meshes inside their shared `/Prototypes/.../Instance` subtree.
  - Engineering identity must attach to the instance `Xform` boundary, while
    child `Mesh` prims remain owned technical specs belonging to that single
    engineering entity.
- **Non-geometric (0-mesh) BIM elements:**
  - In HOOPS CAD, 11 of 900 `UNIQUE_ID` prims have 0 direct `Mesh` children:
    4 `Levels` (which contain descendant element meshes) and 7 `Generic Models`
    with **0 direct and 0 descendant meshes** (purely non-geometric BIM
    objects).
  - Engineering identity extraction must preserve non-geometric identified
    prims rather than filtering strictly to `Mesh`-bearing prims.
- **System families vs. loadable families:**
  - In HOOPS CAD, both system families (`Walls`, `Floors`, `Roofs`, `Pipes`,
    `Ducts`, `Cable Trays`) and loadable families (`Doors`, `Electrical
    Equipment`, `Lighting Fixtures`, `Pipe Fittings`, `Structural Columns`)
    share the uniform `<Level>/<Category>/<Family>/<Instance>` non-instanced
    layout.
  - In `RevitOmniPlugin 203.0`, system families (`Murs`, `Sols`, `Toits`) are
    non-instanced with inline child meshes, whereas loadable families
    (`Portes`, `Fenêtres`) and `Niveaux` are `instanceable = true` referencing
    `/Prototypes/.../Instance`.

### 2.4 Unknown / Unconfirmed Mappings

- **Revit `UniqueId` in `RevitOmniPlugin 203.0`:** Absent in all inspected
  `RevitOmniPlugin 203.0` exports; it is unconfirmed whether any plugin export
  setting enables emitting `UniqueId`.
- **`BIM:Instance:FamilyName` in `RevitOmniPlugin 203.0`:** No
  `BIM:Instance:FamilyName` attribute was emitted in the inspected exports;
  family names appeared only as intermediate `Scope` prim names under
  `/Instances/<Category>/<Family>/`. Profiles must not guess an absent
  `FamilyName` attribute.
- **Explicit Revit `ElementId` in HOOPS CAD `11.3.0`:** Not exported as a
  dedicated attribute (though the 8-hex-digit suffix of Revit `UniqueId`
  corresponds internally to Revit's element ID, it must not be synthesized into
  an authored `ElementId` property without explicit exporter support).
- **English-locale `RevitOmniPlugin 203.0` parameter names:** Only French-UI
  Revit 2024 exports were inspected for `RevitOmniPlugin 203.0`; non-ID
  localized parameter spellings in other locales remain unconfirmed.

## 3. Uniqueness, Persistence, and Collision Evidence

### 3.1 HOOPS CAD Converter (`hoops_cad_converter 11.3.0`)

- `omni:hoops:metadata:UNIQUE_ID`: **900 / 900 distinct** (0 duplicates, 0
  missing, 0 empty).
- `UNIQUE_ID` prefix analysis: **80 distinct 36-character GUID prefixes**
  appeared across the 900 elements of a single `.rvt` model, confirming that
  Revit's `UniqueId` prefix is an editing-episode GUID and **cannot** be used
  as a document identifier.
- `omni:hoops:metadata:tn__IFCParameters_mD:IfcGUID`: **900 / 900 present and
  non-empty** (22-character Base64-like IFC GUIDs), yielding **891 distinct
  values** and **9 exact collision pairs** (18 prims total). Every colliding
  pair consists of two distinct elements with distinct `UNIQUE_ID`s and 1
  direct `Mesh` child each, all within MEP linear run system families:
  - **6 duplicate pairs** in `Pipes` (`FamilyName = "Pipe Types"`,
    `TypeName = "Par défaut"`).
  - **2 duplicate pairs** in `Cable Trays` (`FamilyName = "Cable Tray with
    Fittings"`, `TypeName = "Goulotte à câbles"`).
  - **1 duplicate pair** in `Ducts` (`FamilyName = "Rectangular Duct"`,
    `TypeName = "Par défaut"`).
  - **Conclusion:** In real Revit models, splitting or copying MEP linear runs
    can preserve the same `IfcGUID` parameter across distinct Revit elements
    while Revit assigns distinct `UniqueId`s. Therefore `IfcGUID` is NOT
    guaranteed collision-free in HOOPS CAD exports; `UNIQUE_ID` is the sole
    safe primary key for `revit_hoops_cad`.
- `omni:hoops:metadata:tn__IFCParameters_mD:tn__TypeIfcGUID_lB`: **900 / 900
  present and non-empty**, **108 distinct values**, **70** shared by more than
  one instance (up to **162** instances sharing a single type key), **0**
  cross-category collisions.

### 3.2 Modern Revit Omniverse Plugin (`RevitOmniPlugin 203.0`, `V1 -> V2`)

- `V1` contains **18** BIM instance prims: **18 / 18 unique**
  `BIM:Instance:IfcGUID`, **18 / 18 unique** `BIM:Instance:ElementId`, **6**
  distinct `BIM:Type:tn__TypeIfcGUID_lB` values.
- `V2` contains **23** BIM instance prims: **23 / 23 unique**
  `BIM:Instance:IfcGUID`, **23 / 23 unique** `BIM:Instance:ElementId`, same
  **6** distinct `BIM:Type:tn__TypeIfcGUID_lB` values.
- **Persistence across `V1 -> V2`:**
  - All **18 / 18** surviving elements retained **identical** prim path,
    `BIM:Instance:IfcGUID`, `BIM:Instance:ElementId`, and
    `BIM:Type:tn__TypeIfcGUID_lB`.
  - **5** of the 18 surviving elements underwent real model geometry/property
    edits while keeping their identity untouched:
    - 3 `Murs` instances changed `Longueur` (`9000 -> 8200` on two walls),
      `Surface`, and `Volume`.
    - 1 `Sols` multi-mesh slab changed `Surface` (`57 m² -> 52 m²`), `Volume`
      (`20.65 m³ -> 18.85 m³`), and `tn__Primtre_Vx0A` (`30800 -> 29200`).
    - 1 `Toits` instance changed `Surface` (`57 m² -> 52 m²`) and `Volume`
      (`22.82 m³ -> 20.83 m³`).
  - **5** new elements were added in `V2` (3 `Murs`, 1 instanced `Portes`, 1
    instanced `Fenêtres`), each receiving a fresh unique `IfcGUID` and
    `ElementId` while referencing existing `TypeIfcGUID` values and existing
    `/Prototypes/.../Instance` targets.
- Because `RevitOmniPlugin 203.0` does not emit `UniqueId`, `IfcGUID` is the
  strongest available persistent key for this exporter, but fail-closed
  duplicate detection remains mandatory because Revit MEP models can produce
  duplicate `IfcGUID` values (as demonstrated in Section 3.1).

### 3.3 Legacy Omniverse Revit Connector

- **0 / 58** prims carry any `UniqueId`, `IfcGUID`, `ElementId`, or
  `TypeIfcGUID` attribute.
- Treated as unqualified generic USD; no persistent engineering identity can be
  asserted.

## 4. Identity Scoping Rules & Profile Design Contracts

### 4.1 Three-Level Identity Separation

1. **Technical authored spec key:** `(logical_layer_id, spec_path, spec_kind)`
   tracks every authored prim/property including generic meshes, materials,
   cameras, wrappers, and prototypes.
2. **Engineering entity key:** `(source_model_document, role, native_id)` where
   `role` separates `instance` from `type` and `native_id` is stored verbatim
   as an opaque string (never converted to a synthetic UUID or split to guess a
   document ID).
3. **Physical occurrence key:** placement chain plus anchor path in the
   composed stage. Placing the same referenced model twice yields **one**
   engineering entity identity and **two** distinct physical occurrences.

### 4.2 Profile Contracts

| Profile ID | Selector | Primary Instance ID | Display ID | Derived Type Key | Classification / Display |
| --- | --- | --- | --- | --- | --- |
| `revit_hoops_cad` | `customLayerData.creator` starts with `"hoops_cad_converter"` | `omni:hoops:metadata:UNIQUE_ID` | None (opaque `UNIQUE_ID` only) | `omni:hoops:metadata:tn__IFCParameters_mD:tn__TypeIfcGUID_lB` | `Other:Category`, `Other:tn__FamilyName_mA`, `tn__IdentityData_qC:tn__TypeName_i8` |
| `revit_omni_plugin_203` | `customLayerData.creator` contains `"RevitOmniPlugin 203."` | `BIM:Instance:IfcGUID` | `BIM:Instance:ElementId` (display only) | `BIM:Type:tn__TypeIfcGUID_lB` | `BIM:Instance:Category`, `BIM:Type:Name` |
| Generic fallback (legacy / unmatched) | No matching verified profile | None (technical `PrimPath` only) | None | None | Generic USD type/kind/displayName only |

### 4.3 Non-Negotiable Safety & Enrichment Invariants

- **Fail-closed duplicate rejection:** If two distinct authored prims within
  the same `(source_model_document, role)` scope resolve to the same primary
  native ID, enrichment and identity indexing must **fail closed** with an
  explicit conflict diagnostic. Never silently overwrite, drop, or merge an
  earlier prim's mapping.
- **Zero fabricated persistent UUIDs:** When an exporter omits verified native
  IDs (such as the legacy connector) or an individual prim lacks a verified ID,
  never generate a persistent UUID and never promote unverified prim-name
  numeric suffixes (`Walls_150637`) to engineering IDs.
- **Coexistence of unidentified prims:** Cameras, `Looks`, `/Prototypes/...`,
  structural `IFCSITE`/`IFCBUILDING` wrappers, and child geometry meshes
  coexist cleanly as technical specs alongside identified engineering entities.
- **Owned-layer namespaced `customData` only:** When profile enrichment writes
  namespaced `nemeton` metadata, it targets only verified existing prims in
  owned canonical layers, merges without overwriting unrelated `customData`
  (such as `Revit.materialClass`), creates no synthetic prims, and never
  authors into prototypes or non-owned external layers.

## 5. Current Codebase Alignment & Enrichment Gaps

Inspection of the current `usd_semantic`, `usd_model`, and `project/models`
implementations highlights the exact boundaries to extend in upcoming profile
and extraction work:

- `crates/usd_semantic/src/config.rs`:
  - `IdentityConfig::default()` intentionally ships with empty candidate lists
    and `allow_prim_path_fallback = true`.
  - `SemanticConfig::for_nvidia_revit_connector()` currently configures only
    `BIM:Instance:ElementId`, `BIM:Instance:Category`, and `BIM:Type:Name`,
    leaving `IdentityConfig` candidate lists empty and `family_name_property`
    unset.
- `crates/usd_semantic/src/identity.rs`:
  - `resolve_identity` already enforces priority order
    (`RevitUniqueId > IfcGuid > ApplicationGuid > AssetIdentifier > PrimPath > Synthetic`),
    keeps values opaque, and prefixes keys by `IdentitySource`.
- `crates/usd_model/src/identity.rs`:
  - `EntityKey(String)` is currently unscoped by source model/document and
    entity role (`instance` vs. `type`).
- `crates/usd_semantic/src/extractor.rs`:
  - `extract_stage` inserts extracted entities via
    `entities.insert(entity.key.clone(), entity)`, which **silently overwrites**
    an earlier prim if two distinct prims resolve to the same `EntityKey`.
    Profile-driven ingestion must replace silent overwrites with fail-closed
    collision diagnostics.
  - `extract_metadata` reads `custom` attributes (`is_custom()`) and does not
    yet aggregate multi-mesh child specs under an owning engineering boundary
    or emit derived type indices from `tn__TypeIfcGUID_lB`.
- `src/project/models/{import.rs,cad/config.rs,cad/artifact.rs}`:
  - `ModelImporterRegistry` routes native USD imports vs. the optional
    administrator-attested `usd-convert-cad` binary (`USDHUB_IMPORTERS_CONFIG`
    pointing to `importers.json` with executable/version/help BLAKE3 digests).
  - No profile-driven `nemeton` `customData` enrichment pass is wired into the
    canonical candidate preparation seam yet.

## 6. Unobserved & Blocked Coverage Gaps

The following real-world cases were **not** present in the inspected corpora or
workstation environment and remain explicitly unverified until approved real
samples or converter installations are supplied:

1. **Linked `.rvt` document export layout:** None of the inspected exports
   contained linked Revit models (0 linked-model categories in the HOOPS CAD
   corpus). Exact cross-document nesting, linked-instance prefixes, and
   repeated linked-model placement structure remain unverified.
2. **In-Revit element rename / reparent / move export pair:** The `V1 -> V2`
   `RevitOmniPlugin 203.0` pair verifies persistence across element additions
   and dimension/area/volume edits at unchanged prim paths, but does not yet
   include a real exported prim rename, family/type swap, or level reparent.
3. **Shared nested family instance export:** No inspected export contained
   Revit shared nested family subcomponents exported beneath a host loadable
   family instance.
4. **Live `usd-convert-cad` CLI runtime qualification:** `usd-convert-cad` is
   not installed on this workstation and `USDHUB_IMPORTERS_CONFIG` is unset, so
   live CLI conversion flags, `--version`/`--help` digests, and converter
   output metadata options remain blocked for live runtime execution until an
   approved installation is provisioned.
5. **Multi-locale & multi-version plugin matrix:** Only French-locale Revit
   2024 exports from `RevitOmniPlugin 203.0` and one `hoops_cad_converter
   11.3.0` export were inspected. English/other-locale `RevitOmniPlugin`
   exports and newer/older plugin versions remain unverified.

## 7. Sanitized Contract Fixtures & Characterization Suite

Five deterministic, fully sanitized `#usda 1.0` fixtures under
`crates/usd_semantic/tests/fixtures/source_export_audit/` capture the observed
schemas and edge cases without any private corpus data:

- `revit_hoops_cad_sample.usda` — HOOPS CAD schema with nested `Level`
  `UNIQUE_ID` parent, shared-type walls, multi-mesh floor & door instances,
  truly non-geometric generic model, and a real-world MEP duplicate-`IfcGUID`
  pair with distinct `UNIQUE_ID`s.
- `revit_omni_plugin_203_v1.usda` and `revit_omni_plugin_203_v2.usda` — paired
  `RevitOmniPlugin 203.0` exports exercising `BIM:Instance:IfcGUID` /
  `ElementId` / `BIM:Type:tn__TypeIfcGUID_lB` persistence across geometry and
  property edits, new `V2` additions, non-instanced system families vs.
  `instanceable` `/Prototypes/.../Instance` loadable families, and multi-mesh
  slabs.
- `revit_duplicate_id_conflict.usda` — negative collision fixture with
  duplicate `UNIQUE_ID` and duplicate `BIM:Instance:IfcGUID` pairs verifying
  fail-closed detection.
- `revit_legacy_connector_unqualified.usda` — legacy connector fixture with
  numeric prim-name suffixes, `Revit.materialClass` `customData`, and zero BIM
  IDs verifying generic `PrimPath` fallback without fabricated persistent IDs.

These fixtures are exercised by the integration test suite
`crates/usd_semantic/tests/source_export_audit.rs`.
