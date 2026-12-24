use std::fmt;

use serde::{
    Deserialize, Serialize,
    de::{self, Deserializer, Unexpected, Visitor},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogueManifest {
    pub schema_version: u32,
    pub name: String,
    pub description: String,
    pub manifest_root: String,
    pub suite_root: String,
    pub generated_root: String,
    pub cache_environment: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackManifest {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    pub review_state: ReviewState,
    pub kind: PackKind,
    pub codecs: Vec<String>,
    pub purposes: Vec<String>,
    #[serde(default)]
    pub standards: Vec<StandardReference>,
    pub license: LicenseRecord,
    pub rights: RightsRecord,
    #[serde(default)]
    pub source: Option<SourceRecord>,
    pub materialization: MaterializationRecord,
    #[serde(default)]
    pub asset_inventory: Option<String>,
    #[serde(default)]
    pub assets: Vec<AssetRecord>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssetInventoryManifest {
    pub schema_version: u32,
    pub pack_id: String,
    pub pack_version: String,
    pub assets: Vec<AssetRecord>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewState {
    Planned,
    Reviewed,
    Locked,
    Withdrawn,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum PackKind {
    Generated,
    External,
    Derived,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StandardReference {
    pub identifier: String,
    pub role: String,
    #[serde(default)]
    pub clauses: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LicenseRecord {
    pub expression: String,
    pub name: String,
    #[serde(default)]
    pub local_files: Vec<String>,
    pub evidence_url: String,
    pub reviewed_on: String,
    pub notes: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum Permission {
    Permitted,
    Prohibited,
    Conditional,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RightsRecord {
    pub access: Permission,
    pub redistribution: Permission,
    pub modification: Permission,
    pub commercial_use: Permission,
    pub publish_derivatives: Permission,
    pub publish_benchmarks: Permission,
    pub ml_training: Permission,
    pub weights_redistribution: Permission,
    pub notes: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRecord {
    pub landing_page: String,
    #[serde(default)]
    pub download_url: Option<String>,
    pub terms_url: String,
    #[serde(default)]
    pub upstream_revision: Option<String>,
    #[serde(default)]
    pub archive_filename: Option<String>,
    #[serde(default)]
    pub archive_sha256: Option<String>,
    pub requires_manual_acquisition: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MaterializationRecord {
    pub directory: String,
    #[serde(default)]
    pub generator: Option<String>,
    #[serde(default)]
    pub expected_tree_sha256: Option<String>,
    pub layout: String,
    pub notes: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssetRecord {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub media_type: String,
    pub semantics: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SuiteManifest {
    pub schema_version: u32,
    pub id: String,
    pub revision: u32,
    pub name: String,
    pub description: String,
    pub layer: u8,
    pub purposes: Vec<String>,
    pub gating: bool,
    pub missing_policy: MissingPolicy,
    pub packs: Vec<SuitePack>,
    #[serde(default)]
    pub inspection: Option<InspectionPlan>,
    #[serde(default)]
    pub decoded_pixel_comparison: Option<DecodedPixelComparisonPlan>,
    #[serde(default)]
    pub rendered_pixel_comparison: Option<RenderedPixelComparisonPlan>,
    #[serde(default)]
    pub extended_codestream_comparison: Option<ExtendedCodestreamComparisonPlan>,
    #[serde(default)]
    pub jpx_file_comparison: Option<JpxFileComparisonPlan>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenderedPixelComparisonPlan {
    pub pack_id: String,
    pub standard: String,
    pub clauses: Vec<String>,
    pub retrieval_commit: String,
    pub cases: Vec<RenderedPixelComparisonCase>,
    /// JPH test files of ISO/IEC 15444-4:2024 G.5, each offered as one or
    /// more `B_MAGB` variants of the same content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jph_cases: Vec<RenderedJphCase>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenderedPixelComparisonCase {
    pub id: String,
    pub input: String,
    pub reference: String,
    #[serde(deserialize_with = "deserialize_rendered_u32")]
    pub width: u32,
    #[serde(deserialize_with = "deserialize_rendered_u32")]
    pub height: u32,
    #[serde(deserialize_with = "deserialize_rendered_u8")]
    pub components: u8,
    #[serde(deserialize_with = "deserialize_rendered_u8")]
    pub bits_per_sample: u8,
    pub rendered_colour_space: RenderedColourSpace,
    pub reference_layout: RenderedReferenceLayout,
    pub peak_error_limit: f64,
}

/// One JPH test file compared with one reference. `component` is absent for a
/// rendered sRGB image. Otherwise it names, in codestream order, the
/// reconstructed image component after any inverse RCT or ICT the codestream
/// signals, never the pre-transform component.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenderedJphCase {
    pub id: String,
    pub reference: String,
    #[serde(
        default,
        deserialize_with = "deserialize_some_rendered_u16",
        skip_serializing_if = "Option::is_none"
    )]
    pub component: Option<u16>,
    #[serde(deserialize_with = "deserialize_rendered_u32")]
    pub width: u32,
    #[serde(deserialize_with = "deserialize_rendered_u32")]
    pub height: u32,
    #[serde(deserialize_with = "deserialize_rendered_u8")]
    pub components: u8,
    #[serde(deserialize_with = "deserialize_rendered_u8")]
    pub bits_per_sample: u8,
    pub rendered_colour_space: RenderedColourSpace,
    pub reference_layout: RenderedReferenceLayout,
    pub peak_error_limit: f64,
    pub variants: Vec<RenderedJphVariant>,
}

impl RenderedJphCase {
    /// Selects the variant with the greatest `B_MAGB` that does not exceed the
    /// decoder's declared `M_MAGB`; `None` means the case is not applicable.
    /// Assumes a validated plan, whose variants strictly increase in `B_MAGB`.
    pub fn select_variant(&self, m_magb: u8) -> Option<&RenderedJphVariant> {
        self.variants
            .iter()
            .rev()
            .find(|variant| variant.b_magb <= m_magb)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenderedJphVariant {
    pub input: String,
    #[serde(deserialize_with = "deserialize_rendered_u8")]
    pub b_magb: u8,
}

/// Deserialises rendered-case integer fields using JSON Schema's mathematical
/// integer model, including finite integral floating values and negative zero.
fn deserialize_rendered_u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer
        .deserialize_any(RenderedUnsignedIntegerVisitor::new(
            u64::from(u32::MAX),
            "an unsigned 32-bit mathematical integer",
        ))
        .and_then(|value| u32::try_from(value).map_err(de::Error::custom))
}

fn deserialize_rendered_u8<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer
        .deserialize_any(RenderedUnsignedIntegerVisitor::new(
            u64::from(u8::MAX),
            "an unsigned 8-bit mathematical integer",
        ))
        .and_then(|value| u8::try_from(value).map_err(de::Error::custom))
}

fn deserialize_some_rendered_u16<'de, D>(deserializer: D) -> Result<Option<u16>, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer
        .deserialize_any(RenderedUnsignedIntegerVisitor::new(
            u64::from(u16::MAX),
            "an unsigned 16-bit mathematical integer",
        ))
        .and_then(|value| u16::try_from(value).map_err(de::Error::custom))
        .map(Some)
}

struct RenderedUnsignedIntegerVisitor {
    maximum: u64,
    description: &'static str,
}

impl RenderedUnsignedIntegerVisitor {
    const fn new(maximum: u64, description: &'static str) -> Self {
        Self {
            maximum,
            description,
        }
    }
}

impl<'de> Visitor<'de> for RenderedUnsignedIntegerVisitor {
    type Value = u64;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.description)
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        if value <= self.maximum {
            Ok(value)
        } else {
            Err(E::invalid_value(Unexpected::Unsigned(value), &self))
        }
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        u64::try_from(value)
            .ok()
            .filter(|value| *value <= self.maximum)
            .ok_or_else(|| E::invalid_value(Unexpected::Signed(value), &self))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= self.maximum as f64
        {
            Ok(value as u64)
        } else {
            Err(E::invalid_value(Unexpected::Float(value), &self))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::de::value::{Error, F64Deserializer};

    use super::*;

    #[test]
    fn rendered_unsigned_integer_fields_reject_non_finite_values() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                deserialize_rendered_u32(F64Deserializer::<Error>::new(value)).is_err(),
                "u32 visitor accepted {value}"
            );
            assert!(
                deserialize_rendered_u8(F64Deserializer::<Error>::new(value)).is_err(),
                "u8 visitor accepted {value}"
            );
            assert!(
                deserialize_some_rendered_u16(F64Deserializer::<Error>::new(value)).is_err(),
                "u16 visitor accepted {value}"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub enum RenderedColourSpace {
    #[serde(rename = "sRGB")]
    Srgb,
    /// No colour conversion: one reconstructed image component, after any
    /// inverse component transform, is compared.
    #[serde(rename = "none")]
    NoConversion,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum RenderedReferenceLayout {
    TiffRgbU8Contiguous,
    /// Binary (`P5`) PGM with a maximum value of 255.
    PgmGreyU8,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelComparisonPlan {
    pub pack_id: String,
    pub standard: String,
    pub clauses: Vec<String>,
    pub retrieval_commit: String,
    #[serde(default)]
    pub output_normalisation: Option<DecodedPixelOutputNormalisation>,
    pub cases: Vec<DecodedPixelComparisonCase>,
    #[serde(default)]
    pub choice_groups: Vec<DecodedPixelComparisonChoiceGroup>,
    #[serde(default)]
    pub derived_sets: Vec<DecodedPixelDerivedSet>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelOutputNormalisation {
    pub order_dependent: Vec<DecodedPixelNormalisationStep>,
    pub order_independent: Vec<DecodedPixelNormalisationStep>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum DecodedPixelNormalisationStep {
    ResolutionReduction,
    RecoverFirstCodestreamComponent,
    RoundToNearestInteger,
    ClipToDeclaredSampleRange,
    ReferenceBitDepthArithmeticShift,
    ReferenceGridSubsampling,
    UpperLeftReferenceCrop,
    PlanarComponentDeinterleave,
    BigEndianByteOrder,
    SignExtendToByteBoundary,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelDerivedSet {
    pub id: DecodedPixelDerivedSetId,
    pub profile: u8,
    pub compliance_class: DecodedPixelComplianceClass,
    pub selection: DecodedPixelDerivedSetSelection,
    pub cases: Vec<DecodedPixelDerivedSetCase>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
pub enum DecodedPixelDerivedSetId {
    #[serde(rename = "DS0")]
    Ds0,
    #[serde(rename = "DS1")]
    Ds1,
}

impl DecodedPixelDerivedSetId {
    /// Part 1 profile of the J2K test codestreams this ISO/IEC 15444-4:2024 Table 1 derived
    /// set was transcoded from: DS0 from Profile 0 and DS1 from Profile 1.
    pub fn profile(self) -> u8 {
        match self {
            Self::Ds0 => 0,
            Self::Ds1 => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum DecodedPixelDerivedSetSelection {
    GreatestBMagbNotExceedingMMagb,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelDerivedSetCase {
    pub id: String,
    pub coding_mode: DecodedPixelDerivedSetCodingMode,
    pub reference_case_id: String,
    pub variants: Vec<DecodedPixelDerivedSetVariant>,
}

impl DecodedPixelDerivedSetCase {
    pub fn select_variant(&self, m_magb: u8) -> Option<&DecodedPixelDerivedSetVariant> {
        self.variants
            .iter()
            .rev()
            .find(|variant| variant.b_magb <= m_magb)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
pub enum DecodedPixelDerivedSetCodingMode {
    #[serde(rename = "HTONLY")]
    HtOnly,
    #[serde(rename = "HTMIX")]
    HtMix,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelDerivedSetVariant {
    pub input: String,
    pub b_magb: u8,
    #[serde(default)]
    pub component_limits: Vec<DecodedPixelDerivedSetComponentLimits>,
    #[serde(default)]
    pub alternative_limits: Vec<DecodedPixelDerivedSetAlternativeLimits>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelDerivedSetComponentLimits {
    pub component: u16,
    pub peak_error_limit: u64,
    pub mean_squared_error_limit: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelDerivedSetAlternativeLimits {
    pub alternative_id: String,
    pub peak_error_limit: u64,
    pub mean_squared_error_limit: f64,
}

/// ISO/IEC 15444-4 decoder compliance class (Cclass) of a native comparison.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum DecodedPixelComplianceClass {
    #[serde(rename = "0")]
    Class0,
    #[serde(rename = "1")]
    Class1,
    #[serde(rename = "1HF")]
    Class1Hf,
}

impl DecodedPixelComplianceClass {
    /// Case-ID segment naming this class and `profile`, such as `class1hf-profile1`.
    pub fn conformance_point(self, profile: u8) -> String {
        let class = match self {
            Self::Class0 => "class0",
            Self::Class1 => "class1",
            Self::Class1Hf => "class1hf",
        };
        format!("{class}-profile{profile}")
    }
}

/// ISO/IEC 15444-4:2024 decoder family a native comparison qualifies: J2K decoders under the
/// Table A.1 compliance classes, or HTJ2K decoders under their Tables A.2 and A.3 derived classes.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum DecodedPixelDecoder {
    #[serde(rename = "J2K")]
    J2k,
    #[serde(rename = "HTJ2K")]
    Htj2k,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelComparisonCase {
    pub id: String,
    pub compliance_class: DecodedPixelComplianceClass,
    pub profile: u8,
    pub decoder: DecodedPixelDecoder,
    pub input: String,
    pub reference: String,
    pub component: u16,
    #[serde(default)]
    pub output_window: bool,
    #[serde(default)]
    pub output_origin_x: u32,
    #[serde(default)]
    pub output_origin_y: u32,
    pub resolution_reduction: u8,
    pub width: u32,
    pub height: u32,
    pub bits_per_sample: u8,
    pub signed: bool,
    pub peak_error_limit: u64,
    pub mean_squared_error_limit: f64,
    /// HTJ2K input only: the `B_MAGB` value its CAP marker segment signals (ISO/IEC
    /// 15444-15:2019, A.3.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b_magb: Option<u8>,
    /// HTJ2K input only: the least `M_MAGB` a decoder must claim for this record's derived
    /// compliance class (ISO/IEC 15444-4:2024, Table A.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_m_magb: Option<u8>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelComparisonChoiceGroup {
    pub id: String,
    pub compliance_class: DecodedPixelComplianceClass,
    pub profile: u8,
    pub decoder: DecodedPixelDecoder,
    pub input: String,
    pub minimum_passing_alternatives: u16,
    pub alternatives: Vec<DecodedPixelComparisonAlternative>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecodedPixelComparisonAlternative {
    pub id: String,
    pub reference: String,
    pub component: u16,
    pub resolution_reduction: u8,
    pub output_origin_x: u32,
    pub output_origin_y: u32,
    pub width: u32,
    pub height: u32,
    pub bits_per_sample: u8,
    pub signed: bool,
    pub peak_error_limit: u64,
    pub mean_squared_error_limit: f64,
}

/// The ISO/IEC 15444-2 codestreams of the informative ISO/IEC 15444-4:2024 Annex H, kept apart
/// from the Annex C and Annex G plans. Annex H states no compliance procedure and no error bound,
/// so the plan carries neither a compliance class nor a limit, and no result of it is a pass.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtendedCodestreamComparisonPlan {
    pub pack_id: String,
    pub standard: String,
    pub clauses: Vec<String>,
    pub retrieval_commit: String,
    pub normative_status: ExtendedCodestreamNormativeStatus,
    pub stated_error_bounds: ExtendedCodestreamStatedErrorBounds,
    pub stated_reference_order: ExtendedCodestreamStatedReferenceOrder,
    pub acceptance: ExtendedCodestreamAcceptance,
    pub cases: Vec<ExtendedCodestreamComparisonCase>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ExtendedCodestreamNormativeStatus {
    Informative,
}

/// What the cited annex says about error bounds, as distinct from what this project does about it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ExtendedCodestreamStatedErrorBounds {
    None,
}

/// What the cited annex says about which output component each reference belongs to. The order each
/// case uses instead is its [`ExtendedCodestreamReferenceOrder`].
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ExtendedCodestreamStatedReferenceOrder {
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ExtendedCodestreamAcceptance {
    /// Report the errors of every component; do not derive a pass or failure from their size.
    MeasuredOnly,
}

/// One extended codestream and the reference of every output image component.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtendedCodestreamComparisonCase {
    pub id: String,
    pub coding_extension: ExtendedCodestreamCodingExtension,
    pub input: String,
    /// `Csiz`: the components recovered by the inverse spatial wavelet transformation.
    pub codestream_components: u16,
    pub reference_order: ExtendedCodestreamReferenceOrder,
    /// PGX references indexed by output image component, after every component and non-linear
    /// transformation the codestream signals, in `reference_order`.
    pub references: Vec<String>,
    /// Sample format shared by every output image component and its reference.
    pub width: u32,
    pub height: u32,
    pub bits_per_sample: u8,
    pub signed: bool,
}

/// How this project ordered a case's references. Annex H states no order.
///
/// The inferred orders were chosen because they make the output of this project's own decoder
/// match. A case that uses one can show that each component's samples match one distinct
/// reference, but not that a decoder puts its output components in the right order.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ExtendedCodestreamReferenceOrder {
    /// Component `i` has the reference whose file name ends in number `i`.
    FileNumber,
    /// The file numbers sorted as text that `pgx` follows: 0, 10 to 19, 1, 20 to 29, 2, and so on.
    InferredFromDecodedSamplesByComponent,
    /// The same sort applied to groups of three consecutive files, each kept in numeric order.
    InferredFromDecodedSamplesByComponentTriple,
}

/// The extended coding tools of ISO/IEC 15444-4:2024 H.1.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum ExtendedCodestreamCodingExtension {
    MultipleComponentTransformation,
    NonLinearTransformation,
}

/// The JPX files of the informative ISO/IEC 15444-4:2024 Annex H, kept apart from the Annex C,
/// Annex G and extended-codestream plans. Annex H states no compliance procedure and no error
/// bound, so the plan carries neither a compliance class nor a limit, and no result of it is a
/// pass.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JpxFileComparisonPlan {
    pub pack_id: String,
    pub standard: String,
    pub clauses: Vec<String>,
    pub retrieval_commit: String,
    pub normative_status: ExtendedCodestreamNormativeStatus,
    pub stated_error_bounds: ExtendedCodestreamStatedErrorBounds,
    pub stated_picture_mapping: JpxStatedPictureMapping,
    pub acceptance: ExtendedCodestreamAcceptance,
    pub cases: Vec<JpxFileComparisonCase>,
    /// Places where a cited text and the locked files disagree. Neither side is corrected.
    pub discrepancies: Vec<JpxDiscrepancy>,
}

/// What the cited annex says about which picture of a file each reference shows. It names the
/// references of each file, and no more. The mapping used is each reference's
/// [`JpxReferenceMapping`].
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum JpxStatedPictureMapping {
    None,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JpxFileComparisonCase {
    pub id: String,
    pub input: String,
    /// The box listing that the Annex H material supplies for `input`.
    pub description: String,
    /// What the file exercises, so that a reader without it can report "not implemented".
    pub features: Vec<JpxFeature>,
    /// One picture for each compositing layer, in sequence order. None of the files has a
    /// Codestream Registration box, so picture `i` is codestream `i`, counting Contiguous
    /// Codestream and Fragment Table boxes in file order (ISO/IEC 15444-2:2021 M.5.1.1 and
    /// M.5.1.3).
    pub pictures: Vec<JpxPicture>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum JpxFeature {
    MultipleCompositingLayers,
    FragmentTable,
    CrossReference,
    NonLinearTransformation,
    HalfFloatPixelFormat,
}

/// The properties of one compositing layer after its headers are resolved against the defaults in
/// the JP2 Header box. Every component has the same sample format.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JpxPicture {
    pub width: u32,
    pub height: u32,
    pub components: u16,
    pub bits_per_sample: u8,
    pub signed: bool,
    pub pixel_format: JpxPixelFormat,
    pub colour_space: JpxColourSpace,
    /// Absent when the material has no reference for this picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<JpxPictureReference>,
}

/// How the bits of a decoded integer sample are to be read.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum JpxPixelFormat {
    /// No Pixel Format box applies.
    Integer,
    /// The Pixel Format box gives binary16 for every channel (ISO/IEC 15444-2:2021 M.11.7.8).
    HalfFloat,
}

/// The enumerated colourspace that applies to a picture.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum JpxColourSpace {
    Srgb,
    Greyscale,
}

/// A TIFF reference with the width and height of its picture. Its first channels are the
/// components of the picture, in order.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JpxPictureReference {
    pub path: String,
    pub mapping: JpxReferenceMapping,
    pub sample_format: JpxReferenceSampleFormat,
    pub bits_per_sample: u8,
    pub extra_channel: JpxReferenceExtraChannel,
    /// Whether the TIFF embeds an ICC profile. The contents of the profile are not recorded.
    pub embedded_icc_profile: bool,
}

/// How this project settled which picture a reference shows. No decode was consulted.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum JpxReferenceMapping {
    /// The file has one picture and one reference.
    SolePicture,
    /// Inferred: picture `i` has the reference whose file name ends in number `i`.
    InferredFromFileNumber,
    /// Inferred: only this picture of the file has the size and channel count of the reference.
    InferredFromPictureShape,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum JpxReferenceSampleFormat {
    UnsignedInteger,
    FloatingPoint,
}

/// What a reference holds after the channels of its picture.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum JpxReferenceExtraChannel {
    None,
    /// An opacity channel at full scale in every pixel, which the file does not have.
    ConstantOpaque,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JpxDiscrepancy {
    pub cases: Vec<String>,
    /// The cited text.
    pub source: String,
    /// What the cited text says, in this project's words.
    pub stated: String,
    /// What the files hold.
    pub found: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InspectionPlan {
    pub pack_id: String,
    pub extensions: Vec<String>,
    pub expected: InspectionExpectation,
    #[serde(default)]
    pub diagnostic_contains: Option<String>,
    pub classifications: Vec<InspectionClassification>,
    #[serde(default)]
    pub overrides: Vec<InspectionOverride>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum InspectionExpectation {
    Accept,
    Reject,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum InspectionFormat {
    J2k,
    Htj2k,
    Jp2,
    Jph,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InspectionClassification {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    pub format: InspectionFormat,
    pub cohort: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InspectionOverride {
    pub path: String,
    pub expected: InspectionExpectation,
    #[serde(default)]
    pub diagnostic_contains: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum MissingPolicy {
    Fail,
    Skip,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SuitePack {
    pub id: String,
    pub version: String,
    pub required: bool,
}
