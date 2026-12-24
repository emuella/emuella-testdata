# Integrating a codec repository

## Layer 1

Keep ordinary unit tests entirely inside the codec repository and under its
Apache-2.0 scope. Tests may use tiny handwritten bytes or project-generated
fixtures. They must not require `emuella-testdata`, a sibling checkout, or a
network connection.

## Layer 2

Add an opt-in harness or `xtask` that accepts, in priority order:

1. an explicit `--testdata` directory;
2. `EMUELLA_TESTDATA_CACHE`; or
3. an already materialized sibling catalogue cache.

The harness should report a skipped suite when data is absent, not silently
download it. A separate user command may invoke the catalogue tool and review
the relevant terms before materialization.

When a suite supplies an `inspection` plan, select candidates from the named
pack's locked inventory by its declared extensions. Apply exactly one path or
path-prefix classification to every candidate, then apply any per-path outcome
override. `emuella-corpus check` rejects empty selections, unclassified or
multiply classified candidates, dead classification rules, duplicate or
unselected overrides, and rejection expectations without a diagnostic. Codec
harnesses should consume this catalogue-owned format, cohort, and acceptance
contract rather than infer it from file names or observed codec behaviour.

When a suite supplies a `decoded_pixel_comparison` plan, consume only its
explicit locked-pack cases. Each case binds one codestream to one PGX component
reference, its logical dimensions and sample format, and inclusive peak-error
and mean-squared-error limits.

Every scalar case and choice group declares the Part 4 decoder compliance
class (`compliance_class`: `"0"`, `"1"` or `"1HF"`) and Part 1 profile
(`profile`: 0 or 1) of the test suite it belongs to, and the decoder family it
qualifies (`decoder`: `"J2K"` or `"HTJ2K"`, the J2K and HTJ2K decoders of
Tables A.1 to A.3). Its ID begins with the matching
`annex-c/class<class>-profile<profile>/` segment, written in lowercase
(`class1hf` for Class 1HF). Select records by those three fields, not by ID
text or file names. A Profile-1 claim at Class 0 or Class 1 also requires every
Profile-0 record at the same class (ISO/IEC 15444-4:2024 C.2.2.1 and C.2.4.1).
Class 1HF is defined only at Profile 1. Class 0 records compare only
component 0, the first codestream component (B.2.5). Class 1 and Class 1HF
records bind one listed reference component each, and their IDs end with
`/component-<component>`; a claim at that class requires every record for each
codestream to pass (B.2.4 and B.2.5). One codestream may appear
in several classes, and in several Class 1 or Class 1HF records for different
components, but belongs to one profile and to at most one record per class and
component. A reference is bound by at most one record, except that the Class
1HF reference set is shared by one J2K and one HTJ2K record (Table C.8). Validate
both paths against the locked inventory
before opening either asset. Compare logical component samples after any
required output normalisation; file-byte equality is not the comparison
contract. Keep protected input, reference, and decoded samples in the
authorised store and process memory, and report only factual identities,
dimensions, pass/fail state, and aggregate errors.

When a suite supplies a `rendered_pixel_comparison` plan, hand it to a
dedicated rendered-output codec worker or runner rather than the native PGX
comparison path. Every case is full-frame: the plan has no native reduction or
region, interpolation parameters, decoded digest or pixel payload, and no
mean-squared-error bound, because Part 4 Annex G (G.3 and Table G.1) states
only a peak-error limit. Apply each case's inclusive aggregate peak-error limit.

Its `cases` cover the nine Annex G JP2 test files. Decode each named JP2
through the codec's rendered API and compare its 8-bit sRGB output with the
named contiguous RGB TIFF. Every Annex G JP2 reference is a 3-component 8-bit
RGB TIFF whatever the file's own component count, bit depth, palette or colour
specification, so the width, height and limit come from Table G.1 while its
component and depth columns describe the test file, not the rendered
reference. The references use either LZW compression with horizontal
differencing or no compression, so a TIFF reader must support both.

Its optional `jph_cases` cover the Annex G JPH set (G.5). A case carries one or
more `variants`, each a JPH input and its `B_MAGB` value in strictly increasing
order. Use the caller-declared `M_MAGB` capability to select the variant with
the greatest `B_MAGB` that does not exceed it; when none qualifies, the case
is not applicable to that decoder. A JPH case without a `component` is a
full-image case for JPH files 1 to 9: it reuses the JP2 file's TIFF reference,
and the validator requires its shape and limit to equal that JP2 case. G.1
does not require a JPH reader to interpret colour, so a decoder qualifies these
cases only through a rendered sRGB route. A JPH case with a `component` selects
one component of JPH file 10 and compares it, with no colour conversion
(`rendered_colour_space = "none"`), to an 8-bit binary PGM (`pgm-grey-u8`)
with an exact limit of 0. The `component` index names the reconstructed image
component in codestream order after any inverse RCT or ICT the codestream
signals, as for Class 1 decoded-pixel cases; it is never the pre-transform
component that Class 0 output normalisation recovers. The references agree
with this reading: the two components whose channel definitions carry the same
association have identical aggregate statistics, although only one of them
lies inside the component transform.

The locked pack deviates from G.5.2 in two factual respects that the contract
follows rather than the clause text: the file 10 references are PGM files
rather than the TIFF names G.5.2 gives, and the file 10 codestream signals the
reversible component transform on its first three components. The JPH limits
remain unconfirmed by a qualifying decoder. Every variant below the greatest
`B_MAGB` of its file may be a lossy transcode, since Part 4 states no
`B_MAGB`-dependent allowance for the JPH set, yet the contract keeps the
Table G.1 limit that G.5.2's identity with the JP2 files implies, and the
exact limit for file 10, including its lower variant, rests on its lossless
provenance. Because a decoder exercises only the variant selected by its
declared `M_MAGB`, a qualification confirms only the variants it selects; a
lower variant's limit stays provisional until a qualification at a lower
claim confirms it.

Resolve every path from the selected locked inventory before opening it, keep
protected and derived pixels in the authorised store and process memory, and
report only pack and case identities, dimensions, pass/fail state and
aggregate peak error. Missing data must skip or fail according to the suite
policy; the worker must not acquire it, copy it into a fallback location or
fall back to a different decode route.

Treat schema validation as a portable shape check, not as inventory or
cross-record validation. `emuella-corpus check` additionally proves that the
selected pack is locked, each path is an exact inventory member classified as
the declared JP2 or JPH format, each input and reference are semantically
distinct, case IDs carry the `annex-g/jp2/` or `annex-g/jph/` prefix and any
`/component-N` suffix that matches the case, case IDs and JP2 inputs are
unique across the plan, and each reference is bound by at most one JP2 case
and at most one JPH case. A JPH input serves either one full-image case or
distinct components of one file. Consumers should fail
closed if either layer rejects the plan.

When one codestream has alternative authoritative outputs, consume its
input-level `choice_group`. Each alternative independently declares its
reference, component, resolution reduction, comparison-window origin in that
selected output resolution, logical format, and limits. Window width and height
come from the declared logical dimensions. The group's
`minimum_passing_alternatives` value defines how many alternatives must pass;
alternatives are choices, not implicitly cumulative requirements. Choice groups
belong only to Class 0, the only class for which Part 4 offers alternative
references (B.2.2 and B.2.5). Alternatives, like scalar cases, admit
reductions of zero to five levels.

When the plan supplies a `derived_set`, match its declared set (`id`: `"DS0"`
or `"DS1"`), profile, compliance class (`compliance_class`: `"0"` or `"1"`,
the same strings as native records), and coding mode to the decoder capability
being qualified. DS0 is the Profile-0 set and DS1 the Profile-1 set (Table 1);
each DS0 set is a subset of the corresponding DS1 set (6.1), so a DS1 claim at
a class also requires the DS0 cases at that class, and the catalogue rejects a
DS1 set without the DS0 set of the same class.
For each case point, use the caller-declared `M_MAGB` capability to select the
variant with the greatest `B_MAGB` that does not exceed it. A case is not
applicable when no variant satisfies that rule; do not substitute the nearest
higher variant. `M_MAGB` belongs to the decoder claim and is deliberately not
fixed by the catalogue, even when a particular qualification run uses 18.

Each derived-set case resolves its `reference_case_id` to exactly one J2K
scalar case or choice group of the same class and profile in the same plan;
the BSET codestreams were transcoded from those J2K test codestreams, and
every J2K record of that class and profile is reused, at most once per coding
mode. A Class 0 derived case compares component 0 through its Class 0 record.
A Class 1 derived case binds one component, its ID ends with
`/component-<component>` and its reference is the Class 1 record for that
component, so a Class 1 claim requires every component case of a codestream
to pass. Cases for different components or classes share one BSET input; an
input names one set, case, coding mode and `B_MAGB`, and never a native
record's input. The selected variant then supplies the
final inclusive peak-error and mean-squared-error limits for every required
component or every reference alternative. These are complete comparison
limits, including any applicable Part 4 addition, rather than deltas for the
harness to reinterpret. Apply the plan's conditional output-normalisation
steps before comparison: order-dependent steps remain ordered, while the
order-independent steps may be applied in any convenient order. The catalogue
step to recover the first codestream component includes reversing decoded
ICT/RCT output when necessary; it does not mean selecting the first
display-colour component. The catalogue contract describes standards-owned
inputs and acceptance bounds; it does not predict whether a particular codec
will pass or reject them.

For suite schema version 1 compatibility, plans without `derived_sets` may omit
`output_normalisation`; existing scalar-only consumers therefore remain valid.
A non-empty `derived_sets` array requires the complete normalisation contract,
and catalogue validation fails closed when it is absent or altered.

The derived-set contracts are based on ISO/IEC 15444-4:2024 | ITU-T T.803
(V3), 6.1, 6.2 and Table 1 (PDF page 16), B.2 and B.2.2 to B.2.5 (PDF pages 24
to 26), C.2.1 and Tables C.1 and C.1bis (PDF pages 31 and 32), C.2.2.3 and
Tables C.4 and C.4bis (PDF pages 35 and 36), C.2.3.3 and Table C.6 (PDF page
37), and C.2.4.3 and Table C.7 (PDF page 38), at retrieval revision
`725ecba70e5d03eff3f6ce9626bb9cb08dd4e0c7` and reviewed bundle revision
`7b3d8d60cd4d4f6c056cd108d928b7f99f492aa9`. The plan records four sets: DS0
and DS1 at Class 0 and Class 1. Table C.1bis lists the DS0 BSETs and their
additions, which apply to Table C.1 at Class 0 (C.2.1.3) and Table C.6 at
Class 1 (C.2.3.3); Table C.4bis lists the DS1 BSETs, whose additions apply to
Table C.4 at Class 0 (C.2.2.3) and Table C.7 at Class 1 (C.2.4.3). Profile 1
has no HTMIX BSET. Each final limit is the base record's limit plus the BSET
addition for its component, with the peak addition scaled by `2^(D - Dref)`
and rounded up and the MSE addition scaled by `4^(D - Dref)`, where `D` is the
base record's reference bit depth and `Dref` the row's reference depth. The
catalogue holds the BSET additions once and recomputes every derived limit in
exact decimal arithmetic. The C.4bis note names Table C.6 where C.2.4.3 names
Table C.7; every C.4bis reference depth is 8 and the only 12-bit Table C.7
reference, P1.04, has no addition, so the reading cannot change a limit.
Annex G remains outside the derived-set contracts.

The Class 0 Profile-1 records (P1.01 to P1.07) transcribe C.2.2, C.2.2.1 to
C.2.2.3 and Table C.4 (PDF pages 35 and 36) at the same retrieval revision,
with B.2.2 and B.2.5 governing P1.04's two alternative references. Table C.4
has no signedness column; each record's `signed = false` is the component-zero
signedness that the codestream SIZ segment and PGX header both declare. Only
P1.04's full-resolution reference is an upper-left output window; every other
Profile-1 reference covers component zero's whole extent at its reduction.

The Class 1 records transcribe C.2.3 to C.2.3.3 and Table C.6 (Profile 0, 35
references, PDF pages 36 and 37) and C.2.4 to C.2.4.3 and Table C.7 (Profile 1,
17 references, PDF page 38) at the same retrieval revision. Each record binds
exactly one listed reference component, and every Class 1 reference in the
locked inventory is bound once. A Class 1 component is the decoded image
component with that index, including any inverse ICT or RCT the codestream
signals: the first-component recovery of B.2.3.1.2 is for Class 0 only, and a
decoder may produce components that are not listed (C.2.3.2). Every Class 1
reference covers its component's whole extent at the stated reduction, so no
Class 1 record is windowed; only P0.08 is reduced, by one level. Table C.7 has
no signedness column, and each Profile-1 record's `signed = false` is the
component signedness both the SIZ segment and the PGX header declare. Table
C.6 prints a height of 149 for `c1p0_14-0.pgx`; the record uses 49, which the
codestream SIZ segment, the PGX header and Table C.1's 13 x 13 two-level
reduction of the same component all give.

The Class 1HF records transcribe A.2 and Table A.3 (PDF pages 21 and 22) and
C.2.5 to C.2.5.3 and Table C.8 (PDF pages 38 and 39) at the same retrieval
revision. Table C.8 lists two codestreams for one set of three references:
`hifi_p1_02.j2k` qualifies J2K decoders (`decoder = "J2K"`, Cclass 1HF), and
`hifi_ht1_02.j2k` qualifies HTJ2K decoders (`decoder = "HTJ2K"`, Cclass 1HFh),
each with its own limits. A J2K claim at Class 1HF therefore requires the
three J2K records to pass, and an HTJ2K claim the three HTJ2K records. These
are the only HTJ2K records outside a derived set: Table C.8 states their limits
directly, so no `B_MAGB` variant selection applies, while Cclass 1HFh itself
requires the decoder to claim `M_MAGB` of at least 20 (Table A.3). Each HTJ2K
record therefore carries `minimum_m_magb = 20` and the codestream's
`b_magb = 14`, which its CAP marker segment signals (ISO/IEC 15444-15:2019
A.3.7, PDF page 37, retrieval revision
`10baf9472429d52f5d6b5f9b7a892dbed395b1db`); J2K records carry neither field.
Run the HTJ2K records only for a decoder claiming at least `minimum_m_magb`,
which also covers the codestream's `b_magb` (6.2). A record's
decoder must match the format the suite's inspection plan assigns to its
input. Every Class 1HF reference is 12-bit, unsigned, 128 x 128, unreduced and
unwindowed; Table C.8 has no signedness column, and both codestreams' SIZ
segments and the PGX headers declare unsigned components. The HTJ2K
codestream's `Rsiz` does not signal Profile 1; its record carries Profile 1
because it belongs to the Class 1HF Profile-1 test suite. Unlike every other
Annex C reference in the pack, the three Class 1HF PGX headers declare
little-endian (`LM`) sample order, so read each header's byte order rather than
assuming big-endian samples.

### Extended codestreams (Annex H)

When a suite supplies an `extended_codestream_comparison` plan, treat it as a
measurement, never as a conformance test. Its four cases bind the ISO/IEC
15444-2 codestreams of ISO/IEC 15444-4:2024 Annex H to all 246 of their PGX
references. Annex H is informative, and H.1 says the material comes without
compliance procedures or error bounds. The plan records both facts
(`normative_status = "informative"` and `stated_error_bounds = "none"`) and the
project's consequence, `acceptance = "measured-only"`. The plan also records
that Annex H does not say which output component each reference belongs to
(`stated_reference_order = "none"`). Neither the schema nor the catalogue tool
accepts a limit, a compliance class or a profile in it.

For each case, decode the whole codestream at full resolution with every layer.
Produce every output image component, after the inverse component or non-linear
transformations it signals, as integers at the declared depth and signedness.
`references[i]` is the reference of output component `i`, in the order that
`reference_order` names (see below), so its length is the output component
count. That count differs from `codestream_components`, the SIZ component count,
when a component transformation creates or discards components: `mct3o` codes two
components and outputs three. Do not derive the pairing from the numbers in the
file names. Read each PGX header; all of these references are 8-bit, unsigned,
480 x 270 and big-endian.

Report the peak absolute error and mean-squared error of each component, or
that the decoder refused or failed the case. Do not report a pass, and do not
count a case towards an Annex C class or an Annex G claim. `coding_extension`
names the tool of H.1 a case exercises, so that a decoder without it can report
the case as not implemented. The catalogue tool rejects a plan that shares an
input or reference with `decoded_pixel_comparison` or
`rendered_pixel_comparison`, whose input is not in an `annex-h/` inspection
cohort, or whose references are not in the order recorded for that codestream.

`reference_order` says how this project ordered the references of a case:

- `file-number` (`mct3o` and `nlt1`): component `i` has the file numbered `i`.
- `inferred-from-decoded-samples-by-component` (`mct1`): the file numbers sorted
  as text, as a file-name sort that ignores punctuation puts them. Components
  0, 1, 2 and so on have files 0, 10 to 19, 1, 20 to 29, 2, 30 to 39, 3, 40 to
  49, 4, 50 to 59, 5, 6, 7, 8 and 9.
- `inferred-from-decoded-samples-by-component-triple` (`mct2`): the same sort
  applied to the 60 groups of three consecutive files, each group kept in
  numeric order. The components have files 0 to 2, 30 to 59, 3 to 5, 60 to 89, 6
  to 8, and so on.

This project inferred the last two orders from the output of its own decoder;
Annex H does not state them. Up to suite revision 26 both cases were in
file-number order. The decoder's peak error was then 1 for component 0 of `mct1`
and components 0 to 2 of `mct2`, and at least 107 for every other component
([emuella-j2k#285](https://github.com/emuella/emuella-j2k/pull/285)). In the
inferred orders it was 1 for every component. The order was found on `mct1` and
then tried, by groups of three, on `mct2`.

That sets a limit on both cases. Because a decoder's output chose the pairing,
they cannot show that a decoder puts its output components in the right order.
They can show only that each component's samples match one distinct reference.
A decoder that orders its components differently would report large errors here
without being shown wrong. Say so wherever results of `mct1` or `mct2` are
reported.

`mct3o` and `nlt1` are not limited in this way. Their file-number order was fixed
in suite revision 26, before this project's decoder could decode either
codestream, and has not changed since. In that order the decoder's peak error
was 1 for every component of `mct3o` and 2 for every component of `nlt1`
([emuella-j2k#288](https://github.com/emuella/emuella-j2k/pull/288)). These
errors are measurements, not acceptance limits.

The project sets no limit of its own, for three reasons:

- All four codestreams use the irreversible 9-7 transformation. ISO/IEC
  15444-1:2024 E.1.1.2 leaves the reconstruction parameter to the decoder, so
  correct decoders can differ.
- How far they can differ depends on the magnitude bits actually decoded in
  each code-block, not only on the step sizes in QCD and QCC. A limit taken from
  the signalled steps alone could reject a correct decoder.
- Annex H does not say how the references were made: from the original images,
  or by a decoder with stated reconstruction choices.

Do not turn an observed error into a limit. A later project limit needs its
own derivation, fixed before any decode result is consulted, and a schema
change that labels it as the project's rather than Annex H's.

The contracts follow Annex H, H.1, H.2 and Table H.1 (PDF pages 51 and 52) at
the retrieval revision the Annex C records use. Table H.1 prints no image
dimensions, states an output depth and signedness only for `mct1` (8-bit
unsigned), and gives `nlt1`'s component count only through its reference names.
The remaining values come from the SIZ, CBD and NLT marker segments. Those
segments and the PGX headers agree with each other and with Table H.1. With a
component transformation the CBD marker segment, not SIZ, gives the number and
depth of the output components (ISO/IEC 15444-2:2021 J.2.1 and K.1.2, PDF pages
132, 146 and 147, retrieval revision
`cfb91bb6371f797e23b4a589faa555746fef4be6`). `nlt1` also signals the Part 1
component transformation in COD, which Table H.1 does not mention; it precedes
the non-linear transformation.

### JPX files (Annex H)

When a suite supplies a `jpx_file_comparison` plan, treat it as a measurement,
never as a conformance test. Its three cases bind the JPX files of ISO/IEC
15444-4:2024 H.3 to all four of their TIFF references. The terms are those of
the extended codestreams above: Annex H is informative and gives no compliance
procedure or error bound, so the plan has `acceptance = "measured-only"` and
admits no limit, compliance class or profile. Report errors, or that the reader
refused or failed the case. Do not report a pass, and do not count a case
towards an Annex C class or an Annex G claim. The catalogue tool rejects a plan
that shares an input or reference with any other comparison plan.

`pictures[i]` is compositing layer `i`. None of the files has a Codestream
Registration box, so layer `i` is codestream `i` (ISO/IEC 15444-2:2021 M.5.1.1),
counting Contiguous Codestream and Fragment Table boxes in file order
(M.5.1.3). A picture's fields hold after its headers are resolved against the
defaults in the JP2 Header box (M.5.2.1). `features` names what the file
exercises, each once, so that a reader without it can report the case as not
implemented.

| Case | Pictures | Exercises |
| --- | --- | --- |
| `float` | One, 539 x 359, three signed 16-bit components read as half floats, sRGB | Non-linear transformation; Pixel Format box |
| `multi-img` | Two, each 480 x 270, three unsigned 8-bit components, sRGB | Two compositing layers |
| `reboxing` | 480 x 270, three unsigned 8-bit components, sRGB; and 240 x 135, one unsigned 8-bit component, greyscale | Two compositing layers; Fragment Table boxes; Cross-Reference boxes for the second picture's image header, colour specification and channel definition |

#### Which picture a reference shows

Table H.2 names the references of each file but not the picture each one shows
(`stated_picture_mapping = "none"`). Each reference's `mapping` says how this
project settled it. No file was decoded and no decoder's output was consulted.

- `sole-picture` (`float`): the file has one picture and one reference.
- `inferred-from-file-number` (`multi-img`): picture `i` has the reference whose
  name ends in number `i`. The two pictures have the same size and format, so
  nothing in the headers confirms the inference. If both references show large
  errors, compare them the other way round before suspecting the decoder, and
  report the result rather than exchanging the references.
- `inferred-from-picture-shape` (`reboxing`): the one reference is 480 x 270 with
  three channels, which only the first picture matches. The second picture has
  no reference, so a comparison says nothing about it or about the
  Cross-Reference boxes, which only its headers use.

#### Reading the references

Every reference is an uncompressed, chunky TIFF with one image.

- `float.tif` holds 32-bit floating-point samples, not the half floats of the
  file. Widen the decoded half floats, which is exact, and compare them as
  floating-point values. The reference has values above 1 and none that are
  negative, infinite or NaN; do not clamp either side.
- The two `multi_img` references are big-endian and have a fourth channel that
  the file does not have (`extra_channel = "constant-opaque"`). Compare the first
  three channels. Both embed an ICC profile, whose contents this project has not
  examined, while the file specifies the enumerated sRGB colourspace. Settle what
  the profile describes before attributing a colour difference to a decoder.
- `reboxing.tif` holds the three channels alone, with no ICC profile.

#### Where the texts and the files disagree

`discrepancies` records both sides of each disagreement and corrects neither.
The box listings supplied with the files (`description`) agree with their
structure and header fields, with one exception for `reboxing` below. The
listings do not show the contents of the Media Data boxes, so for `reboxing` they
omit the headers that the Cross-Reference boxes point to and both codestreams.
Those values come from the file itself.

- H.3 counts two test files; Table H.2 lists three, and there are three.
- Table H.2 writes `multi-img` with a hyphen; the files have an underscore.
- The listing of `reboxing` gives each Fragment List box within a Cross-Reference
  box the offset of the Cross-Reference box, 12 bytes too early.
- All three files set MinV to 0 in the File Type box, where Part 2 requires 1.
- `reboxing` departs from Part 2 in five more ways. Media Data boxes separate the
  File Type box from the Reader Requirements box. The Reader Requirements box does
  not list the out-of-order fragments that the file has. The file claims the JPX
  baseline, but its first codestream has fragments out of order and its JP2 Header
  box follows Media Data boxes. A Cross-Reference box lies within a Colour Group
  box, which M.11.4 does not allow but Table H.2 describes.

A reader that enforces these rules refuses the files. Report such a refusal with
the rule. This contract does not say that a reader has to accept them.

The contract follows Annex H, H.1, H.3 and Table H.2 (PDF pages 51 and 52) at the
retrieval revision the Annex C records use, and ISO/IEC 15444-2:2021 M.5.1.1,
M.5.1.3, M.5.2.1, M.8, M.9.2.5, M.9.2.7, M.11.1, M.11.4 and M.11.7.8 (PDF pages
164, 165, 175, 177, 182 to 188 and 206 to 208) at retrieval revision
`cfb91bb6371f797e23b4a589faa555746fef4be6`. The remaining values come from the
boxes, the SIZ, COD and NLT marker segments and the TIFF tags of the locked files.

Do not embed external files with `include_bytes!`, copy them into crate test
directories, or make a test-data repository a Cargo dependency. The harness
should consume paths at runtime.

### Independent generated NITF sources

The generated `jpeg-2000/independent-nitf` pack is an optional Layer 2 source
for NITF C8 ingestion and native JPEG 2000 interoperability. Its
`PROVENANCE.json` binds each NITF image to an exact raw codestream, source
sample semantics, independent decoder identity and pixel hashes. Lossless
consumers may compare against the recipe's coordinate-based arithmetic oracle;
lossy consumers must compare against independently decoded source samples.
Use the [recipe instructions](../recipes/independent-nitf-v1.md) for hash order
and regeneration. Large instances generated from this recipe require their
own retained provenance and qualification evidence; they are not members of
the locked small pack. No NPJE conformance or satellite-product qualification
follows from this suite.

## Layer 3

Commit a small `testdata.lock.toml` to the codec repository. It should contain
only catalogue and pack identities:

```toml
schema_version = 1
catalogue_commit = "<full Git commit>"

[[packs]]
id = "common/generated-core"
version = "1"

[[packs]]
id = "jpeg-xl/conformance"
version = "18181-3-2025-ed2"
archive_sha256 = "<locked digest>"
```

CI checks out the pinned catalogue commit, verifies pre-provisioned or
explicitly acquired data, and records the lockfile with its result. Never use a
floating catalogue branch for a release gate.

## Packaging guardrail

Before publishing a crate or source archive, inspect `cargo package --list`
and the final archive. Cache directories, external golden outputs, conformance
attachments, and third-party derivatives must not appear.

## Result handling

Decoded pixels and recompressed images derived from third-party sources remain
test-data artifacts. Keep them outside the codec repository. Factual results
such as hashes, dimensions, error metrics, timings, and pass/fail states may be
stored in the codec's CI system or benchmark history with the required
attribution and pack identity.
