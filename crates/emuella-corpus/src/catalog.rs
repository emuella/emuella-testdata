use crate::model::{
    AssetInventoryManifest, AssetRecord, CatalogueManifest, DecodedPixelComplianceClass,
    DecodedPixelDecoder, DecodedPixelDerivedSetCodingMode, DecodedPixelDerivedSetId,
    DecodedPixelDerivedSetSelection, DecodedPixelNormalisationStep,
    ExtendedCodestreamCodingExtension, ExtendedCodestreamReferenceOrder, InspectionClassification,
    InspectionExpectation, InspectionFormat, JpxColourSpace, JpxFeature, JpxFileComparisonCase,
    JpxFileComparisonPlan, JpxPicture, JpxPictureReference, JpxPixelFormat, JpxReferenceMapping,
    JpxReferenceSampleFormat, PackKind, PackManifest, RenderedColourSpace, RenderedReferenceLayout,
    ReviewState, SuiteManifest,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub struct CatalogueError(pub(crate) String);

impl CatalogueError {
    pub(crate) fn message(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for CatalogueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for CatalogueError {}

#[derive(Debug)]
pub struct Catalogue {
    root: PathBuf,
    config: CatalogueManifest,
    packs: BTreeMap<String, LocatedPack>,
    suites: BTreeMap<String, LocatedSuite>,
}

#[derive(Debug)]
struct LocatedPack {
    path: PathBuf,
    manifest: PackManifest,
}

#[derive(Debug)]
struct LocatedSuite {
    path: PathBuf,
    manifest: SuiteManifest,
}

#[derive(Clone, Debug, Default)]
pub struct CheckReport {
    pub pack_count: usize,
    pub suite_count: usize,
    pub asset_count: usize,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct VerificationReport {
    pub pack_id: String,
    pub root: PathBuf,
    pub checked_assets: usize,
    pub checked_bytes: u64,
    pub tree_sha256: Option<String>,
}

#[derive(Clone, Debug)]
pub struct InventoryReport {
    pub output: PathBuf,
    pub asset_count: usize,
    pub total_bytes: u64,
    pub tree_sha256: String,
}

impl Catalogue {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CatalogueError> {
        let root = root.as_ref().canonicalize().map_err(|error| {
            CatalogueError::message(format!(
                "failed to resolve catalogue root {}: {error}",
                root.as_ref().display()
            ))
        })?;
        let config_path = root.join("catalog.toml");
        let config: CatalogueManifest = parse_toml(&config_path)?;
        if config.schema_version != 1 {
            return Err(CatalogueError::message(format!(
                "unsupported catalogue schema version {}",
                config.schema_version
            )));
        }

        let mut packs = BTreeMap::new();
        for path in toml_files(&root.join(&config.manifest_root))? {
            let mut manifest: PackManifest = parse_toml(&path)?;
            if let Some(inventory_path) = &manifest.asset_inventory {
                if !manifest.assets.is_empty() {
                    return Err(CatalogueError::message(format!(
                        "pack {} has both inline assets and an external asset inventory",
                        manifest.id
                    )));
                }
                validate_relative_path("asset inventory", inventory_path)?;
                let inventory: AssetInventoryManifest = parse_toml(&root.join(inventory_path))?;
                if inventory.schema_version != 1 {
                    return Err(CatalogueError::message(format!(
                        "pack {} uses unsupported asset inventory schema version {}",
                        manifest.id, inventory.schema_version
                    )));
                }
                if inventory.pack_id != manifest.id || inventory.pack_version != manifest.version {
                    return Err(CatalogueError::message(format!(
                        "asset inventory {} identifies {}@{}, expected {}@{}",
                        inventory_path,
                        inventory.pack_id,
                        inventory.pack_version,
                        manifest.id,
                        manifest.version
                    )));
                }
                manifest.assets = inventory.assets;
            }
            let id = manifest.id.clone();
            if let Some(previous) = packs.insert(
                id.clone(),
                LocatedPack {
                    path: path.clone(),
                    manifest,
                },
            ) {
                return Err(CatalogueError::message(format!(
                    "duplicate pack ID {id} in {} and {}",
                    previous.path.display(),
                    path.display()
                )));
            }
        }

        let mut suites = BTreeMap::new();
        for path in toml_files(&root.join(&config.suite_root))? {
            let manifest: SuiteManifest = parse_toml(&path)?;
            let id = manifest.id.clone();
            if let Some(previous) = suites.insert(
                id.clone(),
                LocatedSuite {
                    path: path.clone(),
                    manifest,
                },
            ) {
                return Err(CatalogueError::message(format!(
                    "duplicate suite ID {id} in {} and {}",
                    previous.path.display(),
                    path.display()
                )));
            }
        }

        Ok(Self {
            root,
            config,
            packs,
            suites,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub fn description(&self) -> &str {
        &self.config.description
    }

    pub fn cache_environment(&self) -> &str {
        &self.config.cache_environment
    }

    pub fn pack_ids(&self) -> impl Iterator<Item = &str> {
        self.packs.keys().map(String::as_str)
    }

    pub fn suite_ids(&self) -> impl Iterator<Item = &str> {
        self.suites.keys().map(String::as_str)
    }

    pub fn pack(&self, id: &str) -> Option<&PackManifest> {
        self.packs.get(id).map(|located| &located.manifest)
    }

    pub fn suite(&self, id: &str) -> Option<&SuiteManifest> {
        self.suites.get(id).map(|located| &located.manifest)
    }

    pub fn default_materialization_root(&self, id: &str) -> Result<PathBuf, CatalogueError> {
        let pack = self
            .pack(id)
            .ok_or_else(|| CatalogueError::message(format!("unknown pack ID {id}")))?;
        Ok(self.root.join(&pack.materialization.directory))
    }

    pub fn check(&self) -> Result<CheckReport, CatalogueError> {
        let mut report = CheckReport {
            pack_count: self.packs.len(),
            suite_count: self.suites.len(),
            ..CheckReport::default()
        };

        if self.config.name.trim().is_empty() || self.config.description.trim().is_empty() {
            return Err(CatalogueError::message(
                "catalogue name and description must not be empty",
            ));
        }
        validate_relative_path("generated_root", &self.config.generated_root)?;

        for located in self.packs.values() {
            let pack = &located.manifest;
            validate_pack(pack, &self.root, &located.path, &mut report)?;
            report.asset_count += pack.assets.len();
        }

        for located in self.suites.values() {
            let suite = &located.manifest;
            validate_id("suite", &suite.id)?;
            if suite.schema_version != 1 {
                return Err(CatalogueError::message(format!(
                    "{} uses unsupported suite schema version {}",
                    located.path.display(),
                    suite.schema_version
                )));
            }
            if !(1..=3).contains(&suite.layer) {
                return Err(CatalogueError::message(format!(
                    "suite {} has invalid layer {}",
                    suite.id, suite.layer
                )));
            }
            if suite.name.trim().is_empty()
                || suite.description.trim().is_empty()
                || suite.purposes.is_empty()
                || suite.packs.is_empty()
            {
                return Err(CatalogueError::message(format!(
                    "suite {} lacks required descriptive content",
                    suite.id
                )));
            }

            let mut referenced = BTreeSet::new();
            for selected in &suite.packs {
                if !referenced.insert(&selected.id) {
                    return Err(CatalogueError::message(format!(
                        "suite {} references pack {} more than once",
                        suite.id, selected.id
                    )));
                }
                let pack = self.packs.get(&selected.id).ok_or_else(|| {
                    CatalogueError::message(format!(
                        "suite {} references unknown pack {}",
                        suite.id, selected.id
                    ))
                })?;
                if pack.manifest.version != selected.version {
                    return Err(CatalogueError::message(format!(
                        "suite {} requests {} version {}, catalogue has {}",
                        suite.id, selected.id, selected.version, pack.manifest.version
                    )));
                }
                if suite.gating && pack.manifest.review_state != ReviewState::Locked {
                    return Err(CatalogueError::message(format!(
                        "gating suite {} includes non-locked pack {}",
                        suite.id, selected.id
                    )));
                }
            }
            if let Some(inspection) = &suite.inspection {
                validate_inspection_plan(suite, inspection, &self.packs)?;
            }
            if let Some(comparison) = &suite.decoded_pixel_comparison {
                validate_decoded_pixel_comparison_plan(suite, comparison, &self.packs)?;
            }
            if let Some(comparison) = &suite.rendered_pixel_comparison {
                validate_rendered_pixel_comparison_plan(suite, comparison, &self.packs)?;
            }
            if let Some(comparison) = &suite.extended_codestream_comparison {
                validate_extended_codestream_comparison_plan(suite, comparison, &self.packs)?;
            }
            if let Some(comparison) = &suite.jpx_file_comparison {
                validate_jpx_file_comparison_plan(suite, comparison, &self.packs)?;
            }
        }

        Ok(report)
    }

    pub fn verify(
        &self,
        id: &str,
        root: Option<&Path>,
    ) -> Result<VerificationReport, CatalogueError> {
        let pack = self
            .pack(id)
            .ok_or_else(|| CatalogueError::message(format!("unknown pack ID {id}")))?;
        if pack.assets.is_empty() {
            return Err(CatalogueError::message(format!(
                "pack {id} has no locked asset inventory to verify"
            )));
        }
        let root = root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.root.join(&pack.materialization.directory));
        let mut report = VerificationReport {
            pack_id: id.to_owned(),
            root: root.clone(),
            ..VerificationReport::default()
        };
        for asset in &pack.assets {
            validate_relative_path("asset path", &asset.path)?;
            let path = root.join(&asset.path);
            let metadata = fs::metadata(&path).map_err(|error| {
                CatalogueError::message(format!("failed to inspect {}: {error}", path.display()))
            })?;
            if !metadata.is_file() {
                return Err(CatalogueError::message(format!(
                    "asset is not a regular file: {}",
                    path.display()
                )));
            }
            if metadata.len() != asset.bytes {
                return Err(CatalogueError::message(format!(
                    "size mismatch for {}: expected {}, found {}",
                    path.display(),
                    asset.bytes,
                    metadata.len()
                )));
            }
            let digest = sha256_file(&path)?;
            if digest != asset.sha256 {
                return Err(CatalogueError::message(format!(
                    "SHA-256 mismatch for {}: expected {}, found {}",
                    path.display(),
                    asset.sha256,
                    digest
                )));
            }
            report.checked_assets += 1;
            report.checked_bytes += metadata.len();
        }
        if let Some(expected) = &pack.materialization.expected_tree_sha256 {
            let actual_assets = inventory_assets(&root)?;
            let actual = tree_sha256(&actual_assets);
            if &actual != expected {
                return Err(CatalogueError::message(format!(
                    "tree SHA-256 mismatch for {}: expected {}, found {}",
                    root.display(),
                    expected,
                    actual
                )));
            }
            report.tree_sha256 = Some(actual);
        }
        Ok(report)
    }

    pub fn write_inventory(
        &self,
        id: &str,
        root: &Path,
        output: &Path,
    ) -> Result<InventoryReport, CatalogueError> {
        let pack = self
            .pack(id)
            .ok_or_else(|| CatalogueError::message(format!("unknown pack ID {id}")))?;
        let assets = inventory_assets(root)?;
        if assets.is_empty() {
            return Err(CatalogueError::message(format!(
                "cannot inventory an empty tree: {}",
                root.display()
            )));
        }
        let inventory = AssetInventoryManifest {
            schema_version: 1,
            pack_id: pack.id.clone(),
            pack_version: pack.version.clone(),
            assets,
        };
        let encoded = toml::to_string_pretty(&inventory).map_err(|error| {
            CatalogueError::message(format!("failed to encode asset inventory: {error}"))
        })?;
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                CatalogueError::message(format!(
                    "failed to create inventory directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        fs::write(output, encoded).map_err(|error| {
            CatalogueError::message(format!(
                "failed to write asset inventory {}: {error}",
                output.display()
            ))
        })?;
        let total_bytes = inventory.assets.iter().map(|asset| asset.bytes).sum();
        Ok(InventoryReport {
            output: output.to_path_buf(),
            asset_count: inventory.assets.len(),
            total_bytes,
            tree_sha256: tree_sha256(&inventory.assets),
        })
    }
}

/// One component's addition to a base Annex C limit, from ISO/IEC 15444-4:2024 Table C.1bis
/// or Table C.4bis. The MSE addition is decimal text so scaling stays exact.
#[derive(Clone, Copy)]
struct BsetAddition {
    peak_error: u64,
    mean_squared_error: &'static str,
}

/// One HTJ2K BSET codestream row: its Part 4 case number, coding mode, B_MAGB, the reference
/// bit depth its additions apply at, and one addition per codestream component.
struct BsetRow {
    number: u8,
    coding_mode: DecodedPixelDerivedSetCodingMode,
    b_magb: u8,
    reference_depth: u8,
    components: &'static [BsetAddition],
}

const fn add(peak_error: u64, mean_squared_error: &'static str) -> BsetAddition {
    BsetAddition {
        peak_error,
        mean_squared_error,
    }
}

const NONE: BsetAddition = add(0, "0");
const HTONLY: DecodedPixelDerivedSetCodingMode = DecodedPixelDerivedSetCodingMode::HtOnly;
const HTMIX: DecodedPixelDerivedSetCodingMode = DecodedPixelDerivedSetCodingMode::HtMix;

const fn row(
    number: u8,
    coding_mode: DecodedPixelDerivedSetCodingMode,
    b_magb: u8,
    reference_depth: u8,
    components: &'static [BsetAddition],
) -> BsetRow {
    BsetRow {
        number,
        coding_mode,
        b_magb,
        reference_depth,
        components,
    }
}

// Fail-closed transcription of the DS0 BSET rows of ISO/IEC 15444-4:2024 Table C.1bis
// (PDF page 32), ordered by case number, coding mode and B_MAGB. C.2.1.3 adds them to
// Table C.1 for Class 0 and C.2.3.3 adds them to Table C.6 for Class 1.
const DS0_BSET_ROWS: &[BsetRow] = &[
    row(1, HTONLY, 11, 8, &[NONE]),
    row(2, HTONLY, 11, 8, &[add(1, "0.001")]),
    row(2, HTONLY, 12, 8, &[NONE]),
    row(3, HTONLY, 11, 4, &[add(17, "0.15")]),
    row(3, HTONLY, 14, 4, &[NONE]),
    row(
        4,
        HTONLY,
        11,
        8,
        &[add(2, "0.1"), add(2, "0.1"), add(2, "0.1")],
    ),
    row(4, HTONLY, 12, 8, &[NONE, NONE, NONE]),
    row(
        5,
        HTONLY,
        11,
        8,
        &[NONE, add(1, "0.001"), add(1, "0.001"), add(2, "0.001")],
    ),
    row(5, HTONLY, 12, 8, &[NONE, NONE, NONE, NONE]),
    row(
        6,
        HTONLY,
        11,
        12,
        &[add(2500, "75000"), NONE, NONE, add(200, "2000")],
    ),
    row(6, HTONLY, 15, 12, &[NONE, NONE, NONE, add(12, "10.0")]),
    row(6, HTONLY, 18, 12, &[NONE, NONE, NONE, NONE]),
    row(6, HTMIX, 11, 12, &[NONE, NONE, NONE, add(200, "2000")]),
    row(6, HTMIX, 18, 12, &[NONE, NONE, NONE, NONE]),
    row(
        7,
        HTONLY,
        11,
        12,
        &[add(40, "25.0"), add(40, "25.0"), add(50, "25.0")],
    ),
    row(
        7,
        HTONLY,
        15,
        12,
        &[add(2, "0.075"), add(2, "0.05"), add(2, "0.075")],
    ),
    row(7, HTONLY, 16, 12, &[NONE, NONE, NONE]),
    row(
        8,
        HTONLY,
        11,
        12,
        &[add(40, "45.0"), add(40, "30.0"), add(40, "45.0")],
    ),
    row(8, HTONLY, 15, 12, &[NONE, add(1, "0.001"), NONE]),
    row(8, HTONLY, 16, 12, &[NONE, NONE, NONE]),
    row(9, HTONLY, 11, 8, &[NONE]),
    row(10, HTONLY, 11, 8, &[NONE, NONE, NONE]),
    row(11, HTONLY, 10, 8, &[NONE]),
    row(12, HTONLY, 11, 8, &[NONE]),
    row(13, HTONLY, 11, 8, &[NONE, NONE, NONE, NONE]),
    row(14, HTONLY, 11, 8, &[NONE, NONE, NONE]),
    row(15, HTONLY, 11, 4, &[add(17, "0.15")]),
    row(15, HTONLY, 14, 4, &[NONE]),
    row(15, HTMIX, 8, 4, &[NONE]),
    row(16, HTONLY, 11, 8, &[NONE]),
];

// Fail-closed transcription of the DS1 BSET rows of ISO/IEC 15444-4:2024 Table C.4bis
// (PDF page 36), in the same order. C.2.2.3 adds them to Table C.4 for Class 0 and
// C.2.4.3 adds them to Table C.7 for Class 1. Every row's reference depth is 8, so the
// note's mention of Table C.6 instead of Table C.7 cannot change any limit.
const DS1_BSET_ROWS: &[BsetRow] = &[
    row(1, HTONLY, 11, 8, &[add(1, "0.001")]),
    row(1, HTONLY, 12, 8, &[NONE]),
    row(
        2,
        HTONLY,
        11,
        8,
        &[add(2, "0.1"), add(2, "0.1"), add(2, "0.1")],
    ),
    row(2, HTONLY, 12, 8, &[NONE, NONE, NONE]),
    row(
        3,
        HTONLY,
        11,
        8,
        &[NONE, add(1, "0.03"), add(2, "0.05"), add(2, "0.001")],
    ),
    row(3, HTONLY, 12, 8, &[NONE, NONE, NONE, NONE]),
    row(4, HTONLY, 9, 8, &[NONE]),
    row(5, HTONLY, 11, 8, &[NONE, NONE, NONE]),
    row(6, HTONLY, 11, 8, &[NONE, NONE, NONE]),
    row(7, HTONLY, 11, 8, &[NONE, NONE]),
];

fn bset_rows(set: DecodedPixelDerivedSetId) -> &'static [BsetRow] {
    match set {
        DecodedPixelDerivedSetId::Ds0 => DS0_BSET_ROWS,
        DecodedPixelDerivedSetId::Ds1 => DS1_BSET_ROWS,
    }
}

fn coding_mode_names(mode: DecodedPixelDerivedSetCodingMode) -> (&'static str, &'static str) {
    match mode {
        DecodedPixelDerivedSetCodingMode::HtOnly => ("htonly", "ht"),
        DecodedPixelDerivedSetCodingMode::HtMix => ("htmix", "hm"),
    }
}

/// A non-negative decimal held exactly as `mantissa / 10^scale`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExactDecimal {
    mantissa: u128,
    scale: u32,
}

impl ExactDecimal {
    fn parse(text: &str) -> Option<Self> {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        if whole.is_empty()
            || !whole.bytes().all(|byte| byte.is_ascii_digit())
            || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let mut mantissa = 0_u128;
        for byte in whole.bytes().chain(fraction.bytes()) {
            mantissa = mantissa
                .checked_mul(10)?
                .checked_add(u128::from(byte - b'0'))?;
        }
        Some(Self {
            mantissa,
            scale: u32::try_from(fraction.len()).ok()?,
        })
    }

    /// Rust prints a finite `f64` as the shortest decimal that reads back to it, which is the
    /// decimal a TOML record wrote.
    fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        Self::parse(&format!("{value}"))
    }

    fn rescale(self, scale: u32) -> Option<u128> {
        self.mantissa
            .checked_mul(10_u128.checked_pow(scale.checked_sub(self.scale)?)?)
    }

    fn checked_add(self, other: Self) -> Option<Self> {
        let scale = self.scale.max(other.scale);
        Some(Self {
            mantissa: self.rescale(scale)?.checked_add(other.rescale(scale)?)?,
            scale,
        })
    }

    /// Multiplies by `4^exponent`; `1/4 = 25/100`, so negative powers stay exact.
    fn scale_by_power_of_four(self, exponent: i32) -> Option<Self> {
        let magnitude = exponent.unsigned_abs();
        if exponent >= 0 {
            Some(Self {
                mantissa: self.mantissa.checked_mul(4_u128.checked_pow(magnitude)?)?,
                scale: self.scale,
            })
        } else {
            Some(Self {
                mantissa: self.mantissa.checked_mul(25_u128.checked_pow(magnitude)?)?,
                scale: self.scale.checked_add(magnitude.checked_mul(2)?)?,
            })
        }
    }

    fn to_f64(self) -> Option<f64> {
        let digits = self.mantissa.to_string();
        let scale = usize::try_from(self.scale).ok()?;
        let padded = format!("{digits:0>width$}", width = scale + 1);
        let (whole, fraction) = padded.split_at(padded.len() - scale);
        format!("{whole}.{fraction}0").parse().ok()
    }
}

/// Final inclusive limits for one compared component: its base Annex C limit plus the BSET
/// addition, with the peak addition scaled by `2^(D - Dref)` and rounded up and the MSE
/// addition scaled by `4^(D - Dref)` (ISO/IEC 15444-4:2024 Tables C.1bis and C.4bis), where
/// `D` is the base record's reference bit depth and `Dref` the row's reference depth.
fn derived_limits(
    base_peak_error: u64,
    base_mean_squared_error: f64,
    depth: u8,
    reference_depth: u8,
    addition: BsetAddition,
) -> Option<(u64, f64)> {
    let exponent = i32::from(depth) - i32::from(reference_depth);
    let magnitude = exponent.unsigned_abs();
    let peak_error = if exponent >= 0 {
        addition
            .peak_error
            .checked_mul(1_u64.checked_shl(magnitude)?)?
    } else {
        let divisor = 1_u64.checked_shl(magnitude)?;
        addition.peak_error.div_ceil(divisor)
    };
    let mean_squared_error = ExactDecimal::from_f64(base_mean_squared_error)?
        .checked_add(
            ExactDecimal::parse(addition.mean_squared_error)?.scale_by_power_of_four(exponent)?,
        )?
        .to_f64()?;
    Some((base_peak_error.checked_add(peak_error)?, mean_squared_error))
}

fn validate_rendered_pixel_comparison_plan(
    suite: &SuiteManifest,
    comparison: &crate::model::RenderedPixelComparisonPlan,
    packs: &BTreeMap<String, LocatedPack>,
) -> Result<(), CatalogueError> {
    let selected = suite
        .packs
        .iter()
        .find(|selected| selected.id == comparison.pack_id)
        .ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} rendered-pixel plan names unselected pack {}",
                suite.id, comparison.pack_id
            ))
        })?;
    let pack = packs.get(&comparison.pack_id).ok_or_else(|| {
        CatalogueError::message("rendered-pixel comparison pack disappeared from catalogue")
    })?;
    if selected.version != pack.manifest.version {
        return Err(CatalogueError::message(format!(
            "suite {} rendered-pixel plan pack version is not selected",
            suite.id
        )));
    }
    if pack.manifest.review_state != ReviewState::Locked {
        return Err(CatalogueError::message(format!(
            "suite {} rendered-pixel plan requires locked pack {}",
            suite.id, comparison.pack_id
        )));
    }
    if !has_ascii_graphic(&comparison.standard)
        || comparison.clauses.is_empty()
        || comparison
            .clauses
            .iter()
            .any(|clause| !has_ascii_graphic(clause))
        || comparison.clauses.iter().collect::<BTreeSet<_>>().len() != comparison.clauses.len()
        || !is_lower_hex(&comparison.retrieval_commit, 40)
        || comparison.cases.is_empty()
    {
        return Err(CatalogueError::message(format!(
            "suite {} has incomplete rendered-pixel comparison authority or cases",
            suite.id
        )));
    }

    let inventory = pack
        .manifest
        .assets
        .iter()
        .map(|asset| (asset.path.as_str(), asset))
        .collect::<BTreeMap<_, _>>();
    let mut case_ids = BTreeSet::new();
    let mut input_paths = BTreeSet::new();
    let mut reference_paths = BTreeSet::new();
    let mut jp2_cases_by_reference = BTreeMap::new();
    for case in &comparison.cases {
        validate_id("rendered-pixel case", &case.id)?;
        if !case.id.starts_with(RENDERED_JP2_ID_PREFIX) {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel case {} must begin with {RENDERED_JP2_ID_PREFIX}",
                suite.id, case.id
            )));
        }
        if !case_ids.insert(case.id.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats rendered-pixel case ID {}",
                suite.id, case.id
            )));
        }
        validate_relative_path("rendered-pixel input", &case.input)?;
        validate_relative_path("rendered-pixel reference", &case.reference)?;
        if case.input == case.reference {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel case {} uses one path as input and reference",
                suite.id, case.id
            )));
        }
        if !input_paths.insert(case.input.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats rendered-pixel input {}",
                suite.id, case.input
            )));
        }
        if !reference_paths.insert(case.reference.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats rendered-pixel reference {}",
                suite.id, case.reference
            )));
        }
        let input = inventory.get(case.input.as_str()).ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} rendered-pixel case {} input is absent from the locked inventory",
                suite.id, case.id
            ))
        })?;
        let reference = inventory.get(case.reference.as_str()).ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} rendered-pixel case {} reference is absent from the locked inventory",
                suite.id, case.id
            ))
        })?;
        if Path::new(&input.path)
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("jp2")
            || Path::new(&reference.path)
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("tif")
        {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel case {} requires a .jp2 input and .tif reference",
                suite.id, case.id
            )));
        }
        if input.media_type != "image/jp2" || reference.media_type != "image/tiff" {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel case {} has an unsupported inventory media type",
                suite.id, case.id
            )));
        }
        if case.width == 0
            || case.height == 0
            || case.components != 3
            || case.bits_per_sample != 8
            || case.rendered_colour_space != RenderedColourSpace::Srgb
            || case.reference_layout != RenderedReferenceLayout::TiffRgbU8Contiguous
            || !case.peak_error_limit.is_finite()
            || case.peak_error_limit < 0.0
        {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel case {} has unsupported full-frame shape, colour, layout, or error limit",
                suite.id, case.id
            )));
        }
        if !inspection_format_matches(
            suite,
            &comparison.pack_id,
            &case.input,
            InspectionFormat::Jp2,
        ) {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel case {} input is not classified as JP2 by the inspection plan",
                suite.id, case.id
            )));
        }
        jp2_cases_by_reference.insert(case.reference.as_str(), case);
    }

    let mut jph_references = BTreeSet::new();
    let mut jph_inputs = BTreeMap::new();
    for case in &comparison.jph_cases {
        validate_id("rendered-pixel JPH case", &case.id)?;
        if !case.id.starts_with(RENDERED_JPH_ID_PREFIX) {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel JPH case {} must begin with {RENDERED_JPH_ID_PREFIX}",
                suite.id, case.id
            )));
        }
        let id_names_component = match case.component {
            None => !case.id.contains("/component-"),
            Some(component) => {
                case.id.matches("/component-").count() == 1
                    && case.id.ends_with(&format!("/component-{component}"))
            }
        };
        if !id_names_component {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel JPH case {} ID does not match its component",
                suite.id, case.id
            )));
        }
        if !case_ids.insert(case.id.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats rendered-pixel case ID {}",
                suite.id, case.id
            )));
        }
        validate_relative_path("rendered-pixel reference", &case.reference)?;
        if !jph_references.insert(case.reference.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats rendered-pixel JPH reference {}",
                suite.id, case.reference
            )));
        }
        let reference = inventory.get(case.reference.as_str()).ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} rendered-pixel JPH case {} reference is absent from the locked inventory",
                suite.id, case.id
            ))
        })?;
        let reference_extension = Path::new(&reference.path)
            .extension()
            .and_then(|extension| extension.to_str());
        let valid_shape = match case.component {
            None => {
                case.components == 3
                    && case.rendered_colour_space == RenderedColourSpace::Srgb
                    && case.reference_layout == RenderedReferenceLayout::TiffRgbU8Contiguous
                    && reference_extension == Some("tif")
                    && reference.media_type == "image/tiff"
            }
            Some(component) => {
                component < MAX_CODESTREAM_COMPONENTS
                    && case.components == 1
                    && case.rendered_colour_space == RenderedColourSpace::NoConversion
                    && case.reference_layout == RenderedReferenceLayout::PgmGreyU8
                    && reference_extension == Some("pgm")
                    && reference.media_type == "image/x-portable-graymap"
            }
        };
        if !valid_shape
            || case.width == 0
            || case.height == 0
            || case.bits_per_sample != 8
            || !case.peak_error_limit.is_finite()
            || case.peak_error_limit < 0.0
        {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel JPH case {} has unsupported shape, colour, layout, reference type, or error limit",
                suite.id, case.id
            )));
        }
        if let Some(jp2) = jp2_cases_by_reference.get(case.reference.as_str()) {
            // G.5.2: a transcoded JPH file has the properties of its JP2 file,
            // so a shared reference carries the same comparison contract.
            if (jp2.width, jp2.height, jp2.components, jp2.bits_per_sample)
                != (
                    case.width,
                    case.height,
                    case.components,
                    case.bits_per_sample,
                )
                || jp2.rendered_colour_space != case.rendered_colour_space
                || jp2.reference_layout != case.reference_layout
                || jp2.peak_error_limit.to_bits() != case.peak_error_limit.to_bits()
            {
                return Err(CatalogueError::message(format!(
                    "suite {} rendered-pixel JPH case {} differs from the JP2 case sharing its reference",
                    suite.id, case.id
                )));
            }
        }
        if case.variants.is_empty() {
            return Err(CatalogueError::message(format!(
                "suite {} rendered-pixel JPH case {} has no B_MAGB variants",
                suite.id, case.id
            )));
        }
        let mut previous_b_magb = None;
        for variant in &case.variants {
            if previous_b_magb.is_some_and(|previous| previous >= variant.b_magb) {
                return Err(CatalogueError::message(format!(
                    "suite {} rendered-pixel JPH case {} variants must have strictly increasing B_MAGB",
                    suite.id, case.id
                )));
            }
            previous_b_magb = Some(variant.b_magb);
            validate_relative_path("rendered-pixel JPH input", &variant.input)?;
            if variant.input == case.reference {
                return Err(CatalogueError::message(format!(
                    "suite {} rendered-pixel JPH case {} uses one path as input and reference",
                    suite.id, case.id
                )));
            }
            let input = inventory.get(variant.input.as_str()).ok_or_else(|| {
                CatalogueError::message(format!(
                    "suite {} rendered-pixel JPH case {} input is absent from the locked inventory",
                    suite.id, case.id
                ))
            })?;
            if Path::new(&input.path)
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("jph")
                || input.media_type != "image/jph"
                || !inspection_format_matches(
                    suite,
                    &comparison.pack_id,
                    &variant.input,
                    InspectionFormat::Jph,
                )
            {
                return Err(CatalogueError::message(format!(
                    "suite {} rendered-pixel JPH case {} input {} is not a JPH file",
                    suite.id, case.id, variant.input
                )));
            }
            // One input serves either one rendered image or a set of distinct
            // per-component references, never both.
            let components = jph_inputs
                .entry(variant.input.as_str())
                .or_insert_with(BTreeSet::new);
            let unique = match case.component {
                None => components.is_empty() && components.insert(None),
                Some(component) => {
                    !components.contains(&None) && components.insert(Some(component))
                }
            };
            if !unique {
                return Err(CatalogueError::message(format!(
                    "suite {} repeats rendered-pixel JPH input {}",
                    suite.id, variant.input
                )));
            }
        }
    }
    Ok(())
}

const RENDERED_JP2_ID_PREFIX: &str = "annex-g/jp2/";
const RENDERED_JPH_ID_PREFIX: &str = "annex-g/jph/";
/// ISO/IEC 15444-1 limits `Csiz` to 16384 components.
const MAX_CODESTREAM_COMPONENTS: u16 = 16_384;

/// Reports whether the suite's inspection plan for `pack_id` assigns exactly
/// `expected` to `input`. Suites without an inspection plan for that pack
/// impose no format constraint.
fn inspection_format_matches(
    suite: &SuiteManifest,
    pack_id: &str,
    input: &str,
    expected: InspectionFormat,
) -> bool {
    let Some(inspection) = suite
        .inspection
        .as_ref()
        .filter(|inspection| inspection.pack_id == pack_id)
    else {
        return true;
    };
    inspection
        .classifications
        .iter()
        .filter(|classification| classification_matches(classification, input))
        .map(|classification| classification.format)
        .eq([expected])
}

/// Reports whether an inspection classification names `path` exactly or by prefix. The
/// inspection plan and every decoder assignment share this one rule.
fn classification_matches(classification: &InspectionClassification, path: &str) -> bool {
    classification.path.as_deref() == Some(path)
        || classification
            .path_prefix
            .as_deref()
            .is_some_and(|prefix| path.starts_with(prefix))
}

fn has_ascii_graphic(value: &str) -> bool {
    value.bytes().any(|byte| (b'!'..=b'~').contains(&byte))
}

const EXTENDED_CODESTREAM_ID_PREFIX: &str = "annex-h/extended/";
const EXTENDED_CODESTREAM_COHORT_PREFIX: &str = "annex-h/";

/// Validates the informative Annex H plan and its separation from the Annex C and Annex G plans.
/// The model already excludes limits and compliance classes from it.
fn validate_extended_codestream_comparison_plan(
    suite: &SuiteManifest,
    comparison: &crate::model::ExtendedCodestreamComparisonPlan,
    packs: &BTreeMap<String, LocatedPack>,
) -> Result<(), CatalogueError> {
    let reject = |detail: String| {
        Err(CatalogueError::message(format!(
            "suite {} extended-codestream {detail}",
            suite.id
        )))
    };
    let Some(selected) = suite
        .packs
        .iter()
        .find(|selected| selected.id == comparison.pack_id)
    else {
        return reject(format!("plan names unselected pack {}", comparison.pack_id));
    };
    let pack = packs.get(&comparison.pack_id).ok_or_else(|| {
        CatalogueError::message("extended-codestream comparison pack disappeared from catalogue")
    })?;
    if selected.version != pack.manifest.version {
        return reject("plan pack version is not selected".into());
    }
    if pack.manifest.review_state != ReviewState::Locked {
        return reject(format!("plan requires locked pack {}", comparison.pack_id));
    }
    if !has_ascii_graphic(&comparison.standard)
        || comparison.clauses.is_empty()
        || !comparison
            .clauses
            .iter()
            .all(|clause| has_ascii_graphic(clause))
        || comparison.clauses.iter().collect::<BTreeSet<_>>().len() != comparison.clauses.len()
        || !is_lower_hex(&comparison.retrieval_commit, 40)
        || comparison.cases.is_empty()
    {
        return reject("plan has incomplete authority or cases".into());
    }

    let inventory = pack
        .manifest
        .assets
        .iter()
        .map(|asset| asset.path.as_str())
        .collect::<BTreeSet<_>>();
    let claimed_elsewhere = annex_c_and_g_paths(suite);
    let mut bound_paths = BTreeSet::new();
    for case in &comparison.cases {
        let id = &case.id;
        validate_id("extended-codestream case", id)?;
        for path in std::iter::once(&case.input).chain(&case.references) {
            validate_relative_path("extended-codestream asset", path)?;
            if !inventory.contains(path.as_str()) {
                return reject(format!(
                    "case {id} names {path}, which is absent from the locked inventory"
                ));
            }
            if claimed_elsewhere.contains(path.as_str()) {
                return reject(format!(
                    "case {id} names {path}, which an Annex C or Annex G comparison also uses"
                ));
            }
            if !bound_paths.insert(path.as_str()) {
                return reject(format!("case {id} repeats {path}"));
            }
        }

        let Some(stem) = file_stem_with_extension(&case.input, "j2k") else {
            return reject(format!("case {id} requires a .j2k input"));
        };
        if id.strip_prefix(EXTENDED_CODESTREAM_ID_PREFIX) != Some(stem) {
            return reject(format!(
                "case {id} must be named {EXTENDED_CODESTREAM_ID_PREFIX}{stem}"
            ));
        }
        if !classified_as_extended_codestream(suite, &comparison.pack_id, &case.input) {
            return reject(format!(
                "case {id} input is not inspected as j2k in an {EXTENDED_CODESTREAM_COHORT_PREFIX} cohort"
            ));
        }

        let component_limit = usize::from(MAX_CODESTREAM_COMPONENTS);
        if !(1..=component_limit).contains(&usize::from(case.codestream_components))
            || !(1..=component_limit).contains(&case.references.len())
            || case.width == 0
            || case.height == 0
            || !(1..=MAX_COMPONENT_BIT_DEPTH).contains(&case.bits_per_sample)
        {
            return reject(format!("case {id} has an invalid component shape"));
        }
        // Without a component transformation, SIZ declares the output components
        // (ISO/IEC 15444-2:2021 K.1.2).
        if case.coding_extension == ExtendedCodestreamCodingExtension::NonLinearTransformation
            && case.references.len() != usize::from(case.codestream_components)
        {
            return reject(format!(
                "case {id} changes the component count without a component transformation"
            ));
        }
        let order = extended_reference_order(stem);
        if case.reference_order != order {
            return reject(format!("case {id} requires reference order {order:?}"));
        }
        let Some(numbers) = extended_reference_numbers(order, case.references.len()) else {
            return reject(format!(
                "case {id} reference count does not fit reference order {order:?}"
            ));
        };
        for (component, (reference, number)) in case.references.iter().zip(numbers).enumerate() {
            if file_stem_with_extension(reference, "pgx")
                != Some(format!("{stem}-{number}").as_str())
            {
                return reject(format!(
                    "case {id} component {component} reference {reference} is not {stem}-{number}.pgx"
                ));
            }
        }
    }
    Ok(())
}

const JPX_FILE_ID_PREFIX: &str = "annex-h/jpx/";

/// Validates the informative Annex H JPX plan and its separation from every other comparison plan.
/// The model already excludes limits and compliance classes from it.
fn validate_jpx_file_comparison_plan(
    suite: &SuiteManifest,
    comparison: &JpxFileComparisonPlan,
    packs: &BTreeMap<String, LocatedPack>,
) -> Result<(), CatalogueError> {
    let reject = |detail: String| {
        Err(CatalogueError::message(format!(
            "suite {} JPX-file {detail}",
            suite.id
        )))
    };
    let Some(selected) = suite
        .packs
        .iter()
        .find(|selected| selected.id == comparison.pack_id)
    else {
        return reject(format!("plan names unselected pack {}", comparison.pack_id));
    };
    let pack = packs.get(&comparison.pack_id).ok_or_else(|| {
        CatalogueError::message("JPX-file comparison pack disappeared from catalogue")
    })?;
    if selected.version != pack.manifest.version {
        return reject("plan pack version is not selected".into());
    }
    if pack.manifest.review_state != ReviewState::Locked {
        return reject(format!("plan requires locked pack {}", comparison.pack_id));
    }
    if !has_ascii_graphic(&comparison.standard)
        || comparison.clauses.is_empty()
        || !comparison
            .clauses
            .iter()
            .all(|clause| has_ascii_graphic(clause))
        || has_duplicates(&comparison.clauses)
        || !is_lower_hex(&comparison.retrieval_commit, 40)
        || comparison.cases.is_empty()
    {
        return reject("plan has incomplete authority or cases".into());
    }

    let inventory = pack
        .manifest
        .assets
        .iter()
        .map(|asset| asset.path.as_str())
        .collect::<BTreeSet<_>>();
    let mut claimed_elsewhere = annex_c_and_g_paths(suite);
    if let Some(extended) = &suite.extended_codestream_comparison {
        for case in &extended.cases {
            claimed_elsewhere.insert(&case.input);
            claimed_elsewhere.extend(case.references.iter().map(String::as_str));
        }
    }
    let mut bound_paths = BTreeSet::new();
    for case in &comparison.cases {
        let id = &case.id;
        validate_id("JPX-file case", id)?;
        let references = case
            .pictures
            .iter()
            .filter_map(|picture| picture.reference.as_ref())
            .map(|reference| &reference.path);
        for path in [&case.input, &case.description]
            .into_iter()
            .chain(references)
        {
            validate_relative_path("JPX-file asset", path)?;
            if !inventory.contains(path.as_str()) {
                return reject(format!(
                    "case {id} names {path}, which is absent from the locked inventory"
                ));
            }
            if claimed_elsewhere.contains(path.as_str()) {
                return reject(format!(
                    "case {id} names {path}, which another comparison plan also uses"
                ));
            }
            if !bound_paths.insert(path.as_str()) {
                return reject(format!("case {id} repeats {path}"));
            }
        }

        let Some(stem) = file_stem_with_extension(&case.input, "jpx") else {
            return reject(format!("case {id} requires a .jpx input"));
        };
        // Catalogue IDs admit no underscore.
        let name = stem.replace('_', "-");
        if id.strip_prefix(JPX_FILE_ID_PREFIX) != Some(name.as_str()) {
            return reject(format!(
                "case {id} must be named {JPX_FILE_ID_PREFIX}{name}"
            ));
        }
        if file_stem_with_extension(&case.description, "txt") != Some(stem) {
            return reject(format!("case {id} description is not {stem}.txt"));
        }
        // No inspection reads JPX files today. One that does must keep them out of a class cohort.
        if suite.inspection.as_ref().is_some_and(|inspection| {
            inspection.pack_id == comparison.pack_id
                && inspection.classifications.iter().any(|classification| {
                    classification_matches(classification, &case.input)
                        && !classification
                            .cohort
                            .starts_with(EXTENDED_CODESTREAM_COHORT_PREFIX)
                })
        }) {
            return reject(format!(
                "case {id} input is inspected outside an {EXTENDED_CODESTREAM_COHORT_PREFIX} cohort"
            ));
        }

        let has = |feature| case.features.contains(&feature);
        let half_float = |picture: &JpxPicture| picture.pixel_format == JpxPixelFormat::HalfFloat;
        if case.features.is_empty()
            || has_duplicates(&case.features)
            || has(JpxFeature::MultipleCompositingLayers) != (case.pictures.len() > 1)
            || has(JpxFeature::HalfFloatPixelFormat) != case.pictures.iter().any(half_float)
        {
            return reject(format!("case {id} features do not fit its pictures"));
        }
        if case
            .pictures
            .iter()
            .all(|picture| picture.reference.is_none())
        {
            return reject(format!("case {id} has no reference"));
        }
        for (index, picture) in case.pictures.iter().enumerate() {
            let components = match picture.colour_space {
                JpxColourSpace::Srgb => 3,
                JpxColourSpace::Greyscale => 1,
            };
            if picture.width == 0
                || picture.height == 0
                || picture.components != components
                || !(1..=MAX_COMPONENT_BIT_DEPTH).contains(&picture.bits_per_sample)
                || (half_float(picture) && picture.bits_per_sample != 16)
            {
                return reject(format!("case {id} picture {index} has an invalid shape"));
            }
            if let Some(reference) = &picture.reference {
                validate_jpx_reference(case, stem, index, picture, reference).or_else(reject)?;
            }
        }
    }

    if let Some(unbound) = inventory
        .iter()
        .find(|path| path.ends_with(".jpx") && !bound_paths.contains(*path))
    {
        return reject(format!("plan leaves {unbound} without a case"));
    }
    for discrepancy in &comparison.discrepancies {
        if discrepancy.cases.is_empty()
            || has_duplicates(&discrepancy.cases)
            || !discrepancy
                .cases
                .iter()
                .all(|id| comparison.cases.iter().any(|case| case.id == *id))
            || ![&discrepancy.source, &discrepancy.stated, &discrepancy.found]
                .into_iter()
                .all(|text| has_ascii_graphic(text))
        {
            return reject(format!(
                "discrepancy with {:?} is incomplete or names an unknown case",
                discrepancy.source
            ));
        }
    }
    Ok(())
}

/// Checks that `reference` can show picture `index`, and that its recorded mapping holds.
fn validate_jpx_reference(
    case: &JpxFileComparisonCase,
    stem: &str,
    index: usize,
    picture: &JpxPicture,
    reference: &JpxPictureReference,
) -> Result<(), String> {
    let id = &case.id;
    let comparable = match (picture.pixel_format, reference.sample_format) {
        (JpxPixelFormat::Integer, JpxReferenceSampleFormat::UnsignedInteger) => {
            !picture.signed && picture.bits_per_sample == reference.bits_per_sample
        }
        // Every binary16 value is exact in binary32.
        (JpxPixelFormat::HalfFloat, JpxReferenceSampleFormat::FloatingPoint) => {
            matches!(reference.bits_per_sample, 16 | 32)
        }
        _ => false,
    };
    if !comparable {
        return Err(format!(
            "case {id} picture {index} and its reference have different sample formats"
        ));
    }
    let shape = |picture: &JpxPicture| (picture.width, picture.height, picture.components);
    let (holds, name) = match reference.mapping {
        JpxReferenceMapping::SolePicture => (case.pictures.len() == 1, stem.to_owned()),
        JpxReferenceMapping::InferredFromFileNumber => {
            (case.pictures.len() > 1, format!("{stem}-{index}"))
        }
        JpxReferenceMapping::InferredFromPictureShape => (
            case.pictures.len() > 1
                && case
                    .pictures
                    .iter()
                    .filter(|other| shape(other) == shape(picture))
                    .count()
                    == 1,
            stem.to_owned(),
        ),
    };
    if !holds || file_stem_with_extension(&reference.path, "tif") != Some(name.as_str()) {
        return Err(format!(
            "case {id} picture {index} reference {} does not fit mapping {:?}",
            reference.path, reference.mapping
        ));
    }
    Ok(())
}

fn has_duplicates<T: Ord>(values: &[T]) -> bool {
    values.iter().collect::<BTreeSet<_>>().len() != values.len()
}

/// The reference order of the Annex H codestream named `stem`. It is fixed here, so that a plan
/// cannot return to another order by changing its label.
fn extended_reference_order(stem: &str) -> ExtendedCodestreamReferenceOrder {
    match stem {
        "mct1" => ExtendedCodestreamReferenceOrder::InferredFromDecodedSamplesByComponent,
        "mct2" => ExtendedCodestreamReferenceOrder::InferredFromDecodedSamplesByComponentTriple,
        _ => ExtendedCodestreamReferenceOrder::FileNumber,
    }
}

/// The number in the reference file name of each output component, or `None` when `count` files do
/// not divide into the order's groups.
fn extended_reference_numbers(
    order: ExtendedCodestreamReferenceOrder,
    count: usize,
) -> Option<Vec<usize>> {
    let group_length = match order {
        ExtendedCodestreamReferenceOrder::FileNumber => return Some((0..count).collect()),
        ExtendedCodestreamReferenceOrder::InferredFromDecodedSamplesByComponent => 1,
        ExtendedCodestreamReferenceOrder::InferredFromDecodedSamplesByComponentTriple => 3,
    };
    if !count.is_multiple_of(group_length) {
        return None;
    }
    let mut groups = (0..count / group_length).collect::<Vec<_>>();
    // Ignoring punctuation, `mct1-10.pgx` sorts before `mct1-1.pgx`, because digits precede `pgx`.
    groups.sort_by_key(|group| format!("{group}pgx"));
    Some(
        groups
            .into_iter()
            .flat_map(|group| (0..group_length).map(move |member| group * group_length + member))
            .collect(),
    )
}

/// ISO/IEC 15444-1 limits a component to 38 bits.
const MAX_COMPONENT_BIT_DEPTH: u8 = 38;

/// Every input and reference path of the suite's Annex C and Annex G comparison plans.
fn annex_c_and_g_paths(suite: &SuiteManifest) -> BTreeSet<&str> {
    let mut paths = BTreeSet::new();
    if let Some(decoded) = &suite.decoded_pixel_comparison {
        for case in &decoded.cases {
            paths.extend([case.input.as_str(), case.reference.as_str()]);
        }
        for group in &decoded.choice_groups {
            paths.insert(group.input.as_str());
            paths.extend(
                group
                    .alternatives
                    .iter()
                    .map(|item| item.reference.as_str()),
            );
        }
        for case in decoded.derived_sets.iter().flat_map(|set| &set.cases) {
            paths.extend(case.variants.iter().map(|variant| variant.input.as_str()));
        }
    }
    if let Some(rendered) = &suite.rendered_pixel_comparison {
        for case in &rendered.cases {
            paths.extend([case.input.as_str(), case.reference.as_str()]);
        }
        for case in &rendered.jph_cases {
            paths.insert(case.reference.as_str());
            paths.extend(case.variants.iter().map(|variant| variant.input.as_str()));
        }
    }
    paths
}

fn file_stem_with_extension<'a>(path: &'a str, extension: &str) -> Option<&'a str> {
    let (stem, found) = path.rsplit('/').next()?.rsplit_once('.')?;
    (found == extension && !stem.is_empty()).then_some(stem)
}

/// Reports whether the suite's inspection plan assigns `input` to the J2K format and an Annex H
/// cohort. Unlike [`inspection_format_matches`], a missing plan or classification fails, because
/// the cohort is what keeps an informative result apart from a class claim.
fn classified_as_extended_codestream(suite: &SuiteManifest, pack_id: &str, input: &str) -> bool {
    suite.inspection.as_ref().is_some_and(|inspection| {
        inspection.pack_id == pack_id
            && inspection
                .classifications
                .iter()
                .filter(|classification| classification_matches(classification, input))
                .map(|classification| {
                    classification.format == InspectionFormat::J2k
                        && classification
                            .cohort
                            .starts_with(EXTENDED_CODESTREAM_COHORT_PREFIX)
                })
                .eq([true])
    })
}

fn validate_decoded_pixel_comparison_plan(
    suite: &SuiteManifest,
    comparison: &crate::model::DecodedPixelComparisonPlan,
    packs: &BTreeMap<String, LocatedPack>,
) -> Result<(), CatalogueError> {
    let selected = suite
        .packs
        .iter()
        .find(|selected| selected.id == comparison.pack_id)
        .ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} decoded-pixel plan names unselected pack {}",
                suite.id, comparison.pack_id
            ))
        })?;
    let pack = packs.get(&comparison.pack_id).ok_or_else(|| {
        CatalogueError::message("decoded-pixel comparison pack disappeared from catalogue")
    })?;
    if selected.version != pack.manifest.version {
        return Err(CatalogueError::message(format!(
            "suite {} decoded-pixel plan pack version is not selected",
            suite.id
        )));
    }
    if comparison.standard.trim().is_empty()
        || comparison.clauses.is_empty()
        || comparison
            .clauses
            .iter()
            .any(|clause| clause.trim().is_empty())
        || !is_lower_hex(&comparison.retrieval_commit, 40)
        || (comparison.cases.is_empty() && comparison.choice_groups.is_empty())
    {
        return Err(CatalogueError::message(format!(
            "suite {} has incomplete decoded-pixel comparison authority or cases",
            suite.id
        )));
    }
    let required_order_dependent = [
        DecodedPixelNormalisationStep::ResolutionReduction,
        DecodedPixelNormalisationStep::RecoverFirstCodestreamComponent,
        DecodedPixelNormalisationStep::RoundToNearestInteger,
        DecodedPixelNormalisationStep::ClipToDeclaredSampleRange,
        DecodedPixelNormalisationStep::ReferenceBitDepthArithmeticShift,
        DecodedPixelNormalisationStep::ReferenceGridSubsampling,
        DecodedPixelNormalisationStep::UpperLeftReferenceCrop,
    ];
    let required_order_independent = BTreeSet::from([
        DecodedPixelNormalisationStep::PlanarComponentDeinterleave,
        DecodedPixelNormalisationStep::BigEndianByteOrder,
        DecodedPixelNormalisationStep::SignExtendToByteBoundary,
    ]);
    if let Some(normalisation) = &comparison.output_normalisation {
        if normalisation.order_dependent != required_order_dependent
            || normalisation
                .order_independent
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
                != required_order_independent
            || normalisation.order_independent.len() != required_order_independent.len()
        {
            return Err(CatalogueError::message(format!(
                "suite {} has an incomplete or incorrectly ordered decoded-output normalisation contract",
                suite.id
            )));
        }
    } else if !comparison.derived_sets.is_empty() {
        return Err(CatalogueError::message(format!(
            "suite {} derived-set contract lacks decoded-output normalisation",
            suite.id
        )));
    }

    let inventory = pack
        .manifest
        .assets
        .iter()
        .map(|asset| (asset.path.as_str(), asset))
        .collect::<BTreeMap<_, _>>();
    let mut case_ids = BTreeSet::new();
    let mut inputs = DecodedInputRegistry::default();
    // Table C.8 binds one Class 1HF reference set to a J2K and an HTJ2K codestream, so only a
    // Class 1HF reference may be shared, and then only once per decoder.
    let mut reference_paths = BTreeMap::new();
    for case in &comparison.cases {
        validate_id("decoded-pixel case", &case.id)?;
        if !case_ids.insert(case.id.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats decoded-pixel case ID {}",
                suite.id, case.id
            )));
        }
        validate_conformance_point(suite, &case.id, case.compliance_class, case.profile)?;
        validate_relative_path("decoded-pixel input", &case.input)?;
        validate_relative_path("decoded-pixel reference", &case.reference)?;
        if case.input == case.reference {
            return Err(CatalogueError::message(format!(
                "suite {} decoded-pixel case {} uses one path as input and reference",
                suite.id, case.id
            )));
        }
        validate_class0_component(suite, &case.id, case.compliance_class, case.component)?;
        validate_component_record_id(suite, &case.id, case.compliance_class, case.component)?;
        validate_decoder(
            suite,
            &comparison.pack_id,
            &case.id,
            case.compliance_class,
            case.decoder,
            &case.input,
        )?;
        validate_htj2k_magnitude_bounds(suite, case)?;
        inputs.register(
            suite,
            &case.input,
            case.compliance_class,
            case.profile,
            case.component,
        )?;
        let input = inventory.get(case.input.as_str()).ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} decoded-pixel case {} input is absent from the locked inventory",
                suite.id, case.id
            ))
        })?;
        let reference = inventory.get(case.reference.as_str()).ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} decoded-pixel case {} reference is absent from the locked inventory",
                suite.id, case.id
            ))
        })?;
        bind_reference(
            suite,
            &mut reference_paths,
            &case.reference,
            case.decoder,
            case.compliance_class,
        )?;
        if Path::new(&input.path)
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("j2k")
            || Path::new(&reference.path)
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("pgx")
        {
            return Err(CatalogueError::message(format!(
                "suite {} decoded-pixel case {} requires a .j2k input and .pgx reference",
                suite.id, case.id
            )));
        }
        if case.resolution_reduction > 5
            || (!case.output_window && (case.output_origin_x != 0 || case.output_origin_y != 0))
            || case.width == 0
            || case.height == 0
            || !(1..=32).contains(&case.bits_per_sample)
            || !case.mean_squared_error_limit.is_finite()
            || case.mean_squared_error_limit < 0.0
        {
            return Err(CatalogueError::message(format!(
                "suite {} decoded-pixel case {} has unsupported geometry, sample format, resolution, or error limits",
                suite.id, case.id
            )));
        }
    }
    for group in &comparison.choice_groups {
        validate_id("decoded-pixel choice group", &group.id)?;
        if !case_ids.insert(group.id.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats decoded-pixel case or group ID {}",
                suite.id, group.id
            )));
        }
        validate_conformance_point(suite, &group.id, group.compliance_class, group.profile)?;
        // Alternative references are defined only for Cclass 0 (ISO/IEC 15444-4:2024 B.2.2 and B.2.5).
        if group.compliance_class != DecodedPixelComplianceClass::Class0 {
            return Err(CatalogueError::message(format!(
                "suite {} decoded-pixel group {} is not a Class 0 alternative-reference group",
                suite.id, group.id
            )));
        }
        validate_relative_path("decoded-pixel input", &group.input)?;
        validate_decoder(
            suite,
            &comparison.pack_id,
            &group.id,
            group.compliance_class,
            group.decoder,
            &group.input,
        )?;
        inputs.register(
            suite,
            &group.input,
            group.compliance_class,
            group.profile,
            0,
        )?;
        let input = inventory.get(group.input.as_str()).ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} decoded-pixel group {} input is absent from the locked inventory",
                suite.id, group.id
            ))
        })?;
        if Path::new(&input.path)
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("j2k")
        {
            return Err(CatalogueError::message(format!(
                "suite {} decoded-pixel group {} requires a .j2k input",
                suite.id, group.id
            )));
        }
        if group.alternatives.is_empty()
            || group.minimum_passing_alternatives == 0
            || usize::from(group.minimum_passing_alternatives) > group.alternatives.len()
        {
            return Err(CatalogueError::message(format!(
                "suite {} decoded-pixel group {} has an invalid alternative pass requirement",
                suite.id, group.id
            )));
        }
        let mut alternative_ids = BTreeSet::new();
        for alternative in &group.alternatives {
            validate_id("decoded-pixel alternative", &alternative.id)?;
            if !alternative_ids.insert(alternative.id.as_str()) {
                return Err(CatalogueError::message(format!(
                    "suite {} decoded-pixel group {} repeats alternative ID {}",
                    suite.id, group.id, alternative.id
                )));
            }
            validate_relative_path("decoded-pixel reference", &alternative.reference)?;
            validate_class0_component(
                suite,
                &group.id,
                group.compliance_class,
                alternative.component,
            )?;
            if group.input == alternative.reference {
                return Err(CatalogueError::message(format!(
                    "suite {} decoded-pixel group {} uses one path as input and reference",
                    suite.id, group.id
                )));
            }
            let reference = inventory
                .get(alternative.reference.as_str())
                .ok_or_else(|| {
                    CatalogueError::message(format!(
                        "suite {} decoded-pixel group {} alternative {} reference is absent from the locked inventory",
                        suite.id, group.id, alternative.id
                    ))
                })?;
            bind_reference(
                suite,
                &mut reference_paths,
                &alternative.reference,
                group.decoder,
                group.compliance_class,
            )?;
            if Path::new(&reference.path)
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("pgx")
            {
                return Err(CatalogueError::message(format!(
                    "suite {} decoded-pixel group {} alternative {} requires a .pgx reference",
                    suite.id, group.id, alternative.id
                )));
            }
            if alternative.resolution_reduction > 5
                || alternative.width == 0
                || alternative.height == 0
                || !(1..=32).contains(&alternative.bits_per_sample)
                || !alternative.mean_squared_error_limit.is_finite()
                || alternative.mean_squared_error_limit < 0.0
            {
                return Err(CatalogueError::message(format!(
                    "suite {} decoded-pixel group {} alternative {} has unsupported geometry, sample format, resolution, or error limits",
                    suite.id, group.id, alternative.id
                )));
            }
        }
    }
    validate_derived_sets(suite, comparison, &inventory, &mut case_ids, &inputs)
}

/// Binds each ISO/IEC 15444-4:2024 Table 1 derived set to its canonical Table C.1bis or
/// Table C.4bis BSET matrix. A derived case reuses the limits of one J2K record at the same
/// class and profile, adding the scaled BSET allowance; Class 0 compares the first component
/// and Class 1 compares each component through its own case.
fn validate_derived_sets<'a>(
    suite: &SuiteManifest,
    comparison: &'a crate::model::DecodedPixelComparisonPlan,
    inventory: &BTreeMap<&str, &AssetRecord>,
    case_ids: &mut BTreeSet<&'a str>,
    inputs: &DecodedInputRegistry<'a>,
) -> Result<(), CatalogueError> {
    let base_cases = comparison
        .cases
        .iter()
        .map(|case| (case.id.as_str(), case))
        .collect::<BTreeMap<_, _>>();
    let base_choice_groups = comparison
        .choice_groups
        .iter()
        .map(|group| (group.id.as_str(), group))
        .collect::<BTreeMap<_, _>>();
    let mut derived_points = BTreeSet::new();
    let mut derived_case_keys = BTreeSet::new();
    for derived_set in &comparison.derived_sets {
        let set_name = match derived_set.id {
            DecodedPixelDerivedSetId::Ds0 => "DS0",
            DecodedPixelDerivedSetId::Ds1 => "DS1",
        };
        let class = derived_set.compliance_class;
        if !derived_points.insert((derived_set.id, class)) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats decoded-pixel derived set {set_name} for one compliance class",
                suite.id
            )));
        }
        if derived_set.profile != derived_set.id.profile()
            || class == DecodedPixelComplianceClass::Class1Hf
            || derived_set.selection
                != DecodedPixelDerivedSetSelection::GreatestBMagbNotExceedingMMagb
            || derived_set.cases.is_empty()
        {
            return Err(CatalogueError::message(format!(
                "suite {} has an unsupported derived-set identity, profile, class, or selection rule",
                suite.id
            )));
        }
        let profile = derived_set.profile;
        let point = class.conformance_point(profile);
        let rows = bset_rows(derived_set.id);
        let mut expected_cases = BTreeMap::new();
        for bset_row in rows {
            let (mode_name, _) = coding_mode_names(bset_row.coding_mode);
            let stem = format!(
                "annex-c/{point}/ds{profile}-{mode_name}/p{profile}-{:02}",
                bset_row.number
            );
            let reference = format!("annex-c/{point}/p{profile}-{:02}", bset_row.number);
            let components = match class {
                DecodedPixelComplianceClass::Class0 => vec![(stem, reference)],
                _ => (0..bset_row.components.len())
                    .map(|component| {
                        (
                            format!("{stem}/component-{component}"),
                            format!("{reference}/component-{component}"),
                        )
                    })
                    .collect(),
            };
            for (case_id, reference) in components {
                expected_cases
                    .entry(case_id)
                    .or_insert_with(|| (reference, bset_row.coding_mode, Vec::new()))
                    .2
                    .push(bset_row);
            }
        }
        let actual_case_ids = derived_set
            .cases
            .iter()
            .map(|case| case.id.as_str())
            .collect::<BTreeSet<_>>();
        if actual_case_ids.len() != derived_set.cases.len()
            || !actual_case_ids
                .iter()
                .copied()
                .eq(expected_cases.keys().map(String::as_str))
        {
            return Err(CatalogueError::message(format!(
                "suite {} {set_name} {point} contract does not contain the exact canonical HTONLY and HTMIX case points",
                suite.id
            )));
        }
        // The BSETs were transcoded from the J2K test codestreams (ISO/IEC 15444-4:2024 6.1),
        // so the set must reuse every J2K record of its class and profile and nothing else;
        // this also confines each `reference_case_id` to a J2K record.
        let expected_references = expected_cases
            .values()
            .map(|(reference, _, _)| reference.as_str())
            .collect::<BTreeSet<_>>();
        let native_references = comparison
            .cases
            .iter()
            .filter(|case| {
                case.decoder == DecodedPixelDecoder::J2k
                    && case.compliance_class == class
                    && case.profile == profile
            })
            .map(|case| case.id.as_str())
            .chain(
                comparison
                    .choice_groups
                    .iter()
                    .filter(|group| {
                        group.decoder == DecodedPixelDecoder::J2k
                            && group.compliance_class == class
                            && group.profile == profile
                    })
                    .map(|group| group.id.as_str()),
            )
            .collect::<BTreeSet<_>>();
        if expected_references != native_references {
            return Err(CatalogueError::message(format!(
                "suite {} {set_name} {point} references do not cover exactly the J2K records of that class and profile",
                suite.id
            )));
        }
        for derived_case in &derived_set.cases {
            validate_id("decoded-pixel derived-set case", &derived_case.id)?;
            validate_id(
                "decoded-pixel derived-set reference case",
                &derived_case.reference_case_id,
            )?;
            if !case_ids.insert(derived_case.id.as_str()) {
                return Err(CatalogueError::message(format!(
                    "suite {} repeats decoded-pixel case, group, or derived-set ID {}",
                    suite.id, derived_case.id
                )));
            }
            if !derived_case_keys.insert((
                derived_case.reference_case_id.as_str(),
                derived_case.coding_mode,
            )) {
                return Err(CatalogueError::message(format!(
                    "suite {} repeats coding mode for decoded-pixel reference case {}",
                    suite.id, derived_case.reference_case_id
                )));
            }
            let (expected_reference, expected_mode, expected_rows) = expected_cases
                .get(derived_case.id.as_str())
                .ok_or_else(|| {
                    CatalogueError::message(format!(
                        "suite {} derived-set case {} is absent from the canonical {set_name} matrix",
                        suite.id, derived_case.id
                    ))
                })?;
            if derived_case.reference_case_id != *expected_reference
                || derived_case.coding_mode != *expected_mode
                || derived_case.variants.is_empty()
            {
                return Err(CatalogueError::message(format!(
                    "suite {} derived-set case {} has an inconsistent identity or no variants",
                    suite.id, derived_case.id
                )));
            }
            let scalar_reference = base_cases.get(derived_case.reference_case_id.as_str());
            let choice_reference = base_choice_groups.get(derived_case.reference_case_id.as_str());
            if scalar_reference.is_some() == choice_reference.is_some() {
                return Err(CatalogueError::message(format!(
                    "suite {} derived-set case {} must resolve to exactly one scalar or choice reference contract",
                    suite.id, derived_case.id
                )));
            }
            if derived_case.variants.len() != expected_rows.len() {
                return Err(CatalogueError::message(format!(
                    "suite {} derived-set case {} does not contain the canonical {set_name} variant matrix",
                    suite.id, derived_case.id
                )));
            }
            let mut previous_b_magb = None;
            for (variant, bset_row) in derived_case.variants.iter().zip(expected_rows.iter()) {
                validate_relative_path("decoded-pixel derived-set input", &variant.input)?;
                if previous_b_magb.is_some_and(|previous| previous >= variant.b_magb) {
                    return Err(CatalogueError::message(format!(
                        "suite {} derived-set case {} variants are not strictly ordered by B_MAGB",
                        suite.id, derived_case.id
                    )));
                }
                previous_b_magb = Some(variant.b_magb);
                let input = inventory.get(variant.input.as_str()).ok_or_else(|| {
                    CatalogueError::message(format!(
                        "suite {} derived-set case {} input is absent from the locked inventory",
                        suite.id, derived_case.id
                    ))
                })?;
                let (_, file_mode) = coding_mode_names(bset_row.coding_mode);
                let number = bset_row.number;
                let expected_input = format!(
                    "files/htj2k_bsets_profile{profile}/p{profile}_{number:02}_bset/ds{profile}_{file_mode}_{number:02}_b{}.j2k",
                    bset_row.b_magb
                );
                if variant.b_magb != bset_row.b_magb || input.path != expected_input {
                    return Err(CatalogueError::message(format!(
                        "suite {} derived-set case {} input does not match the canonical mode, profile, case, or B_MAGB variant",
                        suite.id, derived_case.id
                    )));
                }
                if !inspection_format_matches(
                    suite,
                    &comparison.pack_id,
                    &variant.input,
                    InspectionFormat::Htj2k,
                ) {
                    return Err(CatalogueError::message(format!(
                        "suite {} derived-set case {} input is not classified as HTJ2K",
                        suite.id, derived_case.id
                    )));
                }
                // The canonical path names one set, case, mode and B_MAGB, so cases may share
                // it only across classes and components; it must never serve a native record.
                if inputs.paths.contains(variant.input.as_str()) {
                    return Err(CatalogueError::message(format!(
                        "suite {} repeats decoded-pixel input {}",
                        suite.id, variant.input
                    )));
                }
                let limits_for = |base_peak_error: u64,
                                  base_mean_squared_error: f64,
                                  depth: u8,
                                  component: u16| {
                    bset_row
                        .components
                        .get(usize::from(component))
                        .and_then(|addition| {
                            derived_limits(
                                base_peak_error,
                                base_mean_squared_error,
                                depth,
                                bset_row.reference_depth,
                                *addition,
                            )
                        })
                };
                if let Some(reference) = scalar_reference {
                    let expected = limits_for(
                        reference.peak_error_limit,
                        reference.mean_squared_error_limit,
                        reference.bits_per_sample,
                        reference.component,
                    );
                    if !variant.alternative_limits.is_empty()
                        || variant.component_limits.len() != 1
                        || variant.component_limits[0].component != reference.component
                        || !valid_derived_limits(
                            variant.component_limits[0].mean_squared_error_limit,
                        )
                        || expected.is_none_or(|(peak_error, mean_squared_error)| {
                            variant.component_limits[0].peak_error_limit != peak_error
                                || variant.component_limits[0]
                                    .mean_squared_error_limit
                                    .to_bits()
                                    != mean_squared_error.to_bits()
                        })
                    {
                        return Err(CatalogueError::message(format!(
                            "suite {} derived-set case {} has limits inconsistent with its component reference",
                            suite.id, derived_case.id
                        )));
                    }
                }
                if let Some(reference) = choice_reference {
                    let expected_alternatives = reference
                        .alternatives
                        .iter()
                        .map(|alternative| alternative.id.as_str())
                        .collect::<BTreeSet<_>>();
                    let actual_alternatives = variant
                        .alternative_limits
                        .iter()
                        .map(|limits| limits.alternative_id.as_str())
                        .collect::<BTreeSet<_>>();
                    if !variant.component_limits.is_empty()
                        || variant.alternative_limits.len() != reference.alternatives.len()
                        || actual_alternatives != expected_alternatives
                        || variant.alternative_limits.iter().any(|limits| {
                            let Some(alternative) = reference
                                .alternatives
                                .iter()
                                .find(|alternative| alternative.id == limits.alternative_id)
                            else {
                                return true;
                            };
                            !valid_derived_limits(limits.mean_squared_error_limit)
                                || limits_for(
                                    alternative.peak_error_limit,
                                    alternative.mean_squared_error_limit,
                                    alternative.bits_per_sample,
                                    alternative.component,
                                )
                                .is_none_or(
                                    |(peak_error, mean_squared_error)| {
                                        limits.peak_error_limit != peak_error
                                            || limits.mean_squared_error_limit.to_bits()
                                                != mean_squared_error.to_bits()
                                    },
                                )
                        })
                    {
                        return Err(CatalogueError::message(format!(
                            "suite {} derived-set case {} has limits inconsistent with its choice reference",
                            suite.id, derived_case.id
                        )));
                    }
                }
            }
        }
    }
    // A Profile-1 claim also requires the Profile-0 test at the same class (ISO/IEC
    // 15444-4:2024 C.2.2.1 and C.2.4.1), and each DS0 set is a subset of its DS1 set (6.1).
    if let Some((_, class)) = derived_points.iter().find(|(set, class)| {
        *set == DecodedPixelDerivedSetId::Ds1
            && !derived_points.contains(&(DecodedPixelDerivedSetId::Ds0, *class))
    }) {
        return Err(CatalogueError::message(format!(
            "suite {} DS1 {} contract lacks the DS0 contract at the same class",
            suite.id,
            class.conformance_point(1)
        )));
    }
    Ok(())
}

/// Native comparison inputs, keyed so one codestream can serve several classes and components.
#[derive(Default)]
struct DecodedInputRegistry<'a> {
    paths: BTreeSet<&'a str>,
    profiles: BTreeMap<&'a str, u8>,
    keys: BTreeSet<(DecodedPixelComplianceClass, &'a str, u16)>,
}

impl<'a> DecodedInputRegistry<'a> {
    fn register(
        &mut self,
        suite: &SuiteManifest,
        input: &'a str,
        compliance_class: DecodedPixelComplianceClass,
        profile: u8,
        component: u16,
    ) -> Result<(), CatalogueError> {
        self.paths.insert(input);
        if *self.profiles.entry(input).or_insert(profile) != profile {
            return Err(CatalogueError::message(format!(
                "suite {} assigns decoded-pixel input {input} to more than one profile",
                suite.id
            )));
        }
        if !self.keys.insert((compliance_class, input, component)) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats decoded-pixel input {input} for one compliance class and component",
                suite.id
            )));
        }
        Ok(())
    }
}

/// ISO/IEC 15444-4:2024 C.2 defines Profile-0 and Profile-1 test suites for Class 0 and
/// Class 1, and C.2.5 defines Class 1HF at Profile 1 only. Record IDs name that point.
fn validate_conformance_point(
    suite: &SuiteManifest,
    id: &str,
    compliance_class: DecodedPixelComplianceClass,
    profile: u8,
) -> Result<(), CatalogueError> {
    let defined = match compliance_class {
        DecodedPixelComplianceClass::Class0 | DecodedPixelComplianceClass::Class1 => profile <= 1,
        DecodedPixelComplianceClass::Class1Hf => profile == 1,
    };
    let prefix = format!("annex-c/{}/", compliance_class.conformance_point(profile));
    if !defined || id.strip_prefix(&prefix).is_none_or(str::is_empty) {
        return Err(CatalogueError::message(format!(
            "suite {} decoded-pixel record {id} does not identify a defined Part 4 compliance class and profile",
            suite.id
        )));
    }
    Ok(())
}

/// Cclass 0 decodes only the first codestream component (ISO/IEC 15444-4:2024 B.2.5).
fn validate_class0_component(
    suite: &SuiteManifest,
    id: &str,
    compliance_class: DecodedPixelComplianceClass,
    component: u16,
) -> Result<(), CatalogueError> {
    if compliance_class == DecodedPixelComplianceClass::Class0 && component != 0 {
        return Err(CatalogueError::message(format!(
            "suite {} decoded-pixel record {id} selects a component other than the first for Class 0",
            suite.id
        )));
    }
    Ok(())
}

/// Class 1 and Class 1HF compare every listed component separately (ISO/IEC 15444-4:2024
/// B.2.4 and B.2.5), so their record IDs end with the component they bind.
fn validate_component_record_id(
    suite: &SuiteManifest,
    id: &str,
    compliance_class: DecodedPixelComplianceClass,
    component: u16,
) -> Result<(), CatalogueError> {
    if compliance_class == DecodedPixelComplianceClass::Class0 {
        return Ok(());
    }
    let suffix = format!("/component-{component}");
    let names_component = id.strip_suffix(&suffix).is_some_and(|stem| {
        stem.rsplit_once('/')
            .is_some_and(|(_, codestream)| !codestream.is_empty())
            && stem.matches('/').count() >= 2
    });
    if !names_component {
        return Err(CatalogueError::message(format!(
            "suite {} decoded-pixel record {id} does not end with its component {suffix}",
            suite.id
        )));
    }
    Ok(())
}

/// ISO/IEC 15444-4:2024 C.2.5 is the only test suite that lists HTJ2K test codestreams with
/// their own reference limits (Table C.8, qualifying Cclass 1HFh of Table A.3). Other HTJ2K
/// points derive from J2K records through derived sets. The suite's inspection plan owns each
/// codestream's format, so a record's decoder must match the format it classifies the input as.
fn validate_decoder(
    suite: &SuiteManifest,
    pack_id: &str,
    id: &str,
    compliance_class: DecodedPixelComplianceClass,
    decoder: DecodedPixelDecoder,
    input: &str,
) -> Result<(), CatalogueError> {
    if decoder == DecodedPixelDecoder::Htj2k
        && compliance_class != DecodedPixelComplianceClass::Class1Hf
    {
        return Err(CatalogueError::message(format!(
            "suite {} decoded-pixel record {id} assigns an HTJ2K decoder outside Class 1HF",
            suite.id
        )));
    }
    let expected = match decoder {
        DecodedPixelDecoder::J2k => InspectionFormat::J2k,
        DecodedPixelDecoder::Htj2k => InspectionFormat::Htj2k,
    };
    if !inspection_format_matches(suite, pack_id, input, expected) {
        return Err(CatalogueError::message(format!(
            "suite {} decoded-pixel record {id} decoder does not match the inspection format of {input}",
            suite.id
        )));
    }
    Ok(())
}

/// Binds a reference image to one record. Only ISO/IEC 15444-4:2024 Table C.8 shares a
/// reference set between codestreams, the J2K and HTJ2K Class 1HF pair, so a second binding
/// must be Class 1HF on both sides and use the other decoder.
fn bind_reference<'a>(
    suite: &SuiteManifest,
    bindings: &mut BTreeMap<&'a str, Vec<(DecodedPixelDecoder, DecodedPixelComplianceClass)>>,
    reference: &'a str,
    decoder: DecodedPixelDecoder,
    compliance_class: DecodedPixelComplianceClass,
) -> Result<(), CatalogueError> {
    let existing = bindings.entry(reference).or_default();
    let shareable = existing.iter().all(|(bound_decoder, bound_class)| {
        *bound_decoder != decoder
            && *bound_class == DecodedPixelComplianceClass::Class1Hf
            && compliance_class == DecodedPixelComplianceClass::Class1Hf
    });
    if !shareable {
        return Err(CatalogueError::message(format!(
            "suite {} repeats decoded-pixel reference {reference} outside one Class 1HF J2K and HTJ2K pair",
            suite.id
        )));
    }
    existing.push((decoder, compliance_class));
    Ok(())
}

/// Cclass 1HFh requires `M_MAGB >= 20` (ISO/IEC 15444-4:2024 Table A.3).
const CLASS_1HF_MINIMUM_M_MAGB: u8 = 20;

/// Reports whether `b_magb` is a value ISO/IEC 15444-15:2019 A.3.7 can signal through the
/// `P` field of `Ccap15`: 8, then `P + 8` for `P < 20`, `4(P - 19) + 27` up to `P = 30`,
/// and 74.
fn is_signalled_b_magb(b_magb: u8) -> bool {
    match b_magb {
        8..=27 | 74 => true,
        31..=71 => (b_magb - 27).is_multiple_of(4),
        _ => false,
    }
}

/// An HTJ2K record states the B_MAGB its CAP marker segment signals and the minimum M_MAGB its
/// Part 4 class requires, so a consumer can confirm the decoder's claim covers the codestream
/// (ISO/IEC 15444-4:2024 6.2). J2K records carry neither.
fn validate_htj2k_magnitude_bounds(
    suite: &SuiteManifest,
    case: &crate::model::DecodedPixelComparisonCase,
) -> Result<(), CatalogueError> {
    let valid = match case.decoder {
        DecodedPixelDecoder::J2k => case.b_magb.is_none() && case.minimum_m_magb.is_none(),
        DecodedPixelDecoder::Htj2k => match (case.b_magb, case.minimum_m_magb) {
            (Some(b_magb), Some(minimum_m_magb)) => {
                is_signalled_b_magb(b_magb)
                    && minimum_m_magb == CLASS_1HF_MINIMUM_M_MAGB
                    && b_magb <= minimum_m_magb
            }
            _ => false,
        },
    };
    if !valid {
        return Err(CatalogueError::message(format!(
            "suite {} decoded-pixel record {} has B_MAGB or minimum M_MAGB bounds inconsistent with its decoder and class",
            suite.id, case.id
        )));
    }
    Ok(())
}

fn valid_derived_limits(mean_squared_error_limit: f64) -> bool {
    mean_squared_error_limit.is_finite() && mean_squared_error_limit >= 0.0
}

fn validate_inspection_plan(
    suite: &SuiteManifest,
    inspection: &crate::model::InspectionPlan,
    packs: &BTreeMap<String, LocatedPack>,
) -> Result<(), CatalogueError> {
    let selected = suite
        .packs
        .iter()
        .find(|selected| selected.id == inspection.pack_id)
        .ok_or_else(|| {
            CatalogueError::message(format!(
                "suite {} inspection plan names unselected pack {}",
                suite.id, inspection.pack_id
            ))
        })?;
    let pack = packs
        .get(&inspection.pack_id)
        .ok_or_else(|| CatalogueError::message("inspection pack disappeared from catalogue"))?;
    if selected.version != pack.manifest.version {
        return Err(CatalogueError::message(format!(
            "suite {} inspection plan pack version is not selected",
            suite.id
        )));
    }
    if inspection.extensions.is_empty() || inspection.classifications.is_empty() {
        return Err(CatalogueError::message(format!(
            "suite {} inspection plan has an empty selection or classification set",
            suite.id
        )));
    }
    validate_expected_diagnostic(
        &suite.id,
        "inspection default",
        inspection.expected,
        inspection.diagnostic_contains.as_deref(),
    )?;

    let mut extensions = BTreeSet::new();
    for extension in &inspection.extensions {
        if !matches!(extension.as_str(), ".j2k" | ".htj2k" | ".jp2" | ".jph") {
            return Err(CatalogueError::message(format!(
                "suite {} inspection plan has unsupported extension {extension:?}",
                suite.id
            )));
        }
        if !extensions.insert(extension.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} inspection plan repeats extension {extension}",
                suite.id
            )));
        }
    }

    for classification in &inspection.classifications {
        match (&classification.path, &classification.path_prefix) {
            (Some(path), None) => validate_relative_path("inspection classification path", path)?,
            (None, Some(prefix)) => {
                validate_relative_path("inspection classification path prefix", prefix)?
            }
            _ => {
                return Err(CatalogueError::message(format!(
                    "suite {} inspection classification must set exactly one of path or path_prefix",
                    suite.id
                )));
            }
        }
        if classification.cohort.trim().is_empty() {
            return Err(CatalogueError::message(format!(
                "suite {} inspection classification has an empty cohort",
                suite.id
            )));
        }
    }

    let candidates = pack
        .manifest
        .assets
        .iter()
        .filter(|asset| {
            Path::new(&asset.path)
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| format!(".{extension}").to_ascii_lowercase())
                .is_some_and(|extension| extensions.contains(extension.as_str()))
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Err(CatalogueError::message(format!(
            "suite {} inspection plan selects no inventory assets",
            suite.id
        )));
    }

    let candidate_paths = candidates
        .iter()
        .map(|asset| asset.path.as_str())
        .collect::<BTreeSet<_>>();
    let mut rule_matches = vec![0_usize; inspection.classifications.len()];
    for asset in &candidates {
        let matching = inspection
            .classifications
            .iter()
            .enumerate()
            .filter(|(_, classification)| classification_matches(classification, &asset.path))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if matching.len() != 1 {
            return Err(CatalogueError::message(format!(
                "suite {} inspection candidate {} matches {} classifications, expected one",
                suite.id,
                asset.path,
                matching.len()
            )));
        }
        rule_matches[matching[0]] += 1;
    }
    if let Some((index, _)) = rule_matches
        .iter()
        .enumerate()
        .find(|(_, matches)| **matches == 0)
    {
        return Err(CatalogueError::message(format!(
            "suite {} inspection classification {} matches no candidates",
            suite.id, index
        )));
    }

    let mut override_paths = BTreeSet::new();
    for override_record in &inspection.overrides {
        if !candidate_paths.contains(override_record.path.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} inspection override names unselected path {}",
                suite.id, override_record.path
            )));
        }
        if !override_paths.insert(override_record.path.as_str()) {
            return Err(CatalogueError::message(format!(
                "suite {} inspection plan repeats override {}",
                suite.id, override_record.path
            )));
        }
        validate_expected_diagnostic(
            &suite.id,
            &format!("inspection override {}", override_record.path),
            override_record.expected,
            override_record.diagnostic_contains.as_deref(),
        )?;
    }
    Ok(())
}

fn validate_expected_diagnostic(
    suite_id: &str,
    label: &str,
    expected: InspectionExpectation,
    diagnostic: Option<&str>,
) -> Result<(), CatalogueError> {
    match (expected, diagnostic) {
        (InspectionExpectation::Reject, Some(diagnostic)) if !diagnostic.trim().is_empty() => {
            Ok(())
        }
        (InspectionExpectation::Reject, _) => Err(CatalogueError::message(format!(
            "suite {suite_id} rejected {label} lacks a diagnostic"
        ))),
        (InspectionExpectation::Accept, None) => Ok(()),
        (InspectionExpectation::Accept, Some(_)) => Err(CatalogueError::message(format!(
            "suite {suite_id} accepted {label} must not name a diagnostic"
        ))),
    }
}

fn validate_pack(
    pack: &PackManifest,
    root: &Path,
    source_path: &Path,
    report: &mut CheckReport,
) -> Result<(), CatalogueError> {
    if pack.schema_version != 1 {
        return Err(CatalogueError::message(format!(
            "{} uses unsupported pack schema version {}",
            source_path.display(),
            pack.schema_version
        )));
    }
    validate_id("pack", &pack.id)?;
    if pack.version.trim().is_empty()
        || pack.name.trim().is_empty()
        || pack.description.trim().is_empty()
        || pack.codecs.is_empty()
        || pack.purposes.is_empty()
    {
        return Err(CatalogueError::message(format!(
            "pack {} lacks required descriptive content",
            pack.id
        )));
    }
    if pack.license.expression.trim().is_empty()
        || pack.license.name.trim().is_empty()
        || pack.license.evidence_url.trim().is_empty()
        || pack.license.reviewed_on.trim().is_empty()
    {
        return Err(CatalogueError::message(format!(
            "pack {} has an incomplete licence record",
            pack.id
        )));
    }
    for license_file in &pack.license.local_files {
        validate_relative_path("licence file", license_file)?;
        if !root.join(license_file).is_file() {
            return Err(CatalogueError::message(format!(
                "pack {} references missing licence file {}",
                pack.id, license_file
            )));
        }
    }
    validate_relative_path("materialization directory", &pack.materialization.directory)?;
    if let Some(inventory_path) = &pack.asset_inventory {
        validate_relative_path("asset inventory", inventory_path)?;
        if !root.join(inventory_path).is_file() {
            return Err(CatalogueError::message(format!(
                "pack {} references missing asset inventory {}",
                pack.id, inventory_path
            )));
        }
    }
    if let Some(digest) = &pack.materialization.expected_tree_sha256 {
        validate_sha256("expected tree SHA-256", digest, &pack.id)?;
    }

    match pack.kind {
        PackKind::Generated => {
            if pack
                .materialization
                .generator
                .as_deref()
                .unwrap_or("")
                .is_empty()
            {
                return Err(CatalogueError::message(format!(
                    "generated pack {} has no generator",
                    pack.id
                )));
            }
        }
        PackKind::External | PackKind::Derived => {
            let source = pack.source.as_ref().ok_or_else(|| {
                CatalogueError::message(format!("external pack {} has no source", pack.id))
            })?;
            if source.landing_page.trim().is_empty() || source.terms_url.trim().is_empty() {
                return Err(CatalogueError::message(format!(
                    "external pack {} has incomplete source URLs",
                    pack.id
                )));
            }
            if let Some(digest) = &source.archive_sha256 {
                validate_sha256("archive SHA-256", digest, &pack.id)?;
            }
        }
    }

    if pack.review_state == ReviewState::Locked && pack.assets.is_empty() {
        return Err(CatalogueError::message(format!(
            "locked pack {} has no asset inventory",
            pack.id
        )));
    }
    if pack.review_state == ReviewState::Locked && pack.kind != PackKind::Generated {
        let source = pack.source.as_ref().expect("external source checked above");
        if source.archive_filename.is_none() || source.archive_sha256.is_none() {
            return Err(CatalogueError::message(format!(
                "locked external pack {} has no archive filename and SHA-256",
                pack.id
            )));
        }
        if pack.materialization.expected_tree_sha256.is_none() {
            return Err(CatalogueError::message(format!(
                "locked external pack {} has no expected tree SHA-256",
                pack.id
            )));
        }
    }
    if pack.review_state != ReviewState::Locked {
        report.warnings.push(format!(
            "pack {}@{} is {:?}, not locked",
            pack.id, pack.version, pack.review_state
        ));
    }

    let mut asset_paths = BTreeSet::new();
    for asset in &pack.assets {
        validate_relative_path("asset path", &asset.path)?;
        validate_sha256("asset SHA-256", &asset.sha256, &pack.id)?;
        if asset.media_type.trim().is_empty() || asset.semantics.trim().is_empty() {
            return Err(CatalogueError::message(format!(
                "pack {} asset {} lacks media type or semantics",
                pack.id, asset.path
            )));
        }
        if !asset_paths.insert(&asset.path) {
            return Err(CatalogueError::message(format!(
                "pack {} lists asset {} more than once",
                pack.id, asset.path
            )));
        }
    }
    if let Some(source) = &pack.source
        && let (Some(filename), Some(digest)) = (&source.archive_filename, &source.archive_sha256)
    {
        let archive = pack
            .assets
            .iter()
            .find(|asset| asset.path == *filename)
            .ok_or_else(|| {
                CatalogueError::message(format!(
                    "pack {} archive {} is absent from its asset inventory",
                    pack.id, filename
                ))
            })?;
        if archive.sha256 != *digest {
            return Err(CatalogueError::message(format!(
                "pack {} archive digest disagrees with its asset inventory",
                pack.id
            )));
        }
    }
    Ok(())
}

fn inventory_assets(root: &Path) -> Result<Vec<AssetRecord>, CatalogueError> {
    let root = root.canonicalize().map_err(|error| {
        CatalogueError::message(format!(
            "failed to resolve inventory root {}: {error}",
            root.display()
        ))
    })?;
    let mut files = Vec::new();
    collect_regular_files(&root, &root, &mut files)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
        .into_iter()
        .map(|(relative, path)| {
            let metadata = fs::metadata(&path).map_err(|error| {
                CatalogueError::message(format!("failed to inspect {}: {error}", path.display()))
            })?;
            Ok(AssetRecord {
                media_type: media_type(&relative).to_owned(),
                semantics: asset_semantics(&relative).to_owned(),
                path: relative,
                bytes: metadata.len(),
                sha256: sha256_file(&path)?,
            })
        })
        .collect()
}

fn collect_regular_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<(), CatalogueError> {
    for entry in fs::read_dir(directory).map_err(|error| {
        CatalogueError::message(format!("failed to walk {}: {error}", directory.display()))
    })? {
        let entry = entry.map_err(|error| {
            CatalogueError::message(format!("failed to read directory entry: {error}"))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            CatalogueError::message(format!("failed to inspect {}: {error}", path.display()))
        })?;
        if file_type.is_dir() {
            collect_regular_files(root, &path, files)?;
        } else if file_type.is_file() {
            let relative = path.strip_prefix(root).expect("walk remains under root");
            let relative = relative.to_str().ok_or_else(|| {
                CatalogueError::message(format!(
                    "inventory path is not valid UTF-8: {}",
                    relative.display()
                ))
            })?;
            files.push((relative.replace(std::path::MAIN_SEPARATOR, "/"), path));
        } else {
            return Err(CatalogueError::message(format!(
                "inventory tree contains a non-regular entry: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn tree_sha256(assets: &[AssetRecord]) -> String {
    let mut hasher = Sha256::new();
    for asset in assets {
        hasher.update(asset.sha256.as_bytes());
        hasher.update(b"\t");
        hasher.update(asset.bytes.to_string().as_bytes());
        hasher.update(b"\t");
        hasher.update(asset.path.as_bytes());
        hasher.update(b"\n");
    }
    hex_digest(hasher.finalize().as_slice())
}

fn media_type(path: &str) -> &'static str {
    match Path::new(path).extension().and_then(|value| value.to_str()) {
        Some("zip") => "application/zip",
        Some("j2k") => "image/j2c",
        Some("jp2") => "image/jp2",
        Some("jph") => "image/jph",
        Some("jpx") => "image/jpx",
        Some("pgm") => "image/x-portable-graymap",
        Some("tif") => "image/tiff",
        Some("xml") => "application/xml",
        Some("txt" | "ttx" | "desc" | "pf" | "licence") | None => "text/plain",
        _ => "application/octet-stream",
    }
}

fn asset_semantics(path: &str) -> &'static str {
    if path == "electronic_insert.zip" {
        "Unmodified authoritative ISO electronic-insert archive."
    } else if path.ends_with("COPYRIGHT.txt") || path.ends_with("README.licence") {
        "Embedded rights and attribution notice; preserve unchanged with the pack."
    } else if path.contains("htj2k_bsets") && path.ends_with(".j2k") {
        "HTJ2K conformance codestream."
    } else if path.contains("codestreams_") && path.ends_with(".j2k") {
        "JPEG 2000 conformance codestream."
    } else if path.contains("testfiles_jp2") && path.ends_with(".jp2") {
        "JP2 file-format conformance test file."
    } else if path.contains("testfiles_jph") && path.ends_with(".jph") {
        "JPH file-format conformance test file."
    } else if path.contains("testfiles_jpx") && path.ends_with(".jpx") {
        "JPX file-format conformance test file."
    } else if path.contains("reference_") {
        "Reference image for conformance comparison."
    } else if path.contains("descriptions_") {
        "Conformance test description or comparison parameters."
    } else {
        "Supporting file from the ISO/IEC 15444-4:2024 electronic insert."
    }
}

fn validate_id(kind: &str, id: &str) -> Result<(), CatalogueError> {
    validate_relative_path(&format!("{kind} ID"), id)?;
    if id.is_empty()
        || id.starts_with('.')
        || id.ends_with('/')
        || id.chars().any(|character| {
            !(character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '-' | '/' | '.'))
        })
    {
        return Err(CatalogueError::message(format!("invalid {kind} ID {id:?}")));
    }
    Ok(())
}

fn validate_relative_path(label: &str, value: &str) -> Result<(), CatalogueError> {
    let path = Path::new(value);
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(CatalogueError::message(format!(
            "{label} must be a non-empty relative path: {value:?}"
        )));
    }
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(CatalogueError::message(format!(
            "{label} contains unsafe traversal: {value:?}"
        )));
    }
    Ok(())
}

fn validate_sha256(label: &str, digest: &str, pack_id: &str) -> Result<(), CatalogueError> {
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CatalogueError::message(format!(
            "pack {pack_id} has invalid {label}: {digest:?}"
        )));
    }
    Ok(())
}

fn is_lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_toml<T>(path: &Path) -> Result<T, CatalogueError>
where
    T: serde::de::DeserializeOwned,
{
    let source = fs::read_to_string(path).map_err(|error| {
        CatalogueError::message(format!("failed to read {}: {error}", path.display()))
    })?;
    toml::from_str(&source).map_err(|error| {
        CatalogueError::message(format!("failed to parse {}: {error}", path.display()))
    })
}

fn toml_files(root: &Path) -> Result<Vec<PathBuf>, CatalogueError> {
    let mut files = Vec::new();
    collect_toml_files(root, &mut files).map_err(|error| {
        CatalogueError::message(format!("failed to walk {}: {error}", root.display()))
    })?;
    files.sort();
    Ok(files)
}

fn collect_toml_files(root: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_toml_files(&path, files)?;
        } else if file_type.is_file() && path.extension().is_some_and(|value| value == "toml") {
            files.push(path);
        }
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, CatalogueError> {
    let mut file = fs::File::open(path).map_err(|error| {
        CatalogueError::message(format!("failed to open {}: {error}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            CatalogueError::message(format!("failed to read {}: {error}", path.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_digest(hasher.finalize().as_slice()))
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspection_fixture() -> (SuiteManifest, crate::model::InspectionPlan, Catalogue) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let suite = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("inspection suite exists")
            .manifest
            .clone();
        let inspection = suite.inspection.clone().expect("inspection plan exists");
        (suite, inspection, catalogue)
    }

    /// The repository plan reduced to its original `file3` JP2 case, so the
    /// generic rule tests mutate one known record.
    fn rendered_fixture() -> (
        SuiteManifest,
        crate::model::RenderedPixelComparisonPlan,
        Catalogue,
    ) {
        let (suite, mut comparison, catalogue) = full_rendered_fixture();
        comparison
            .cases
            .retain(|case| case.id == "annex-g/jp2/file3");
        assert_eq!(comparison.cases.len(), 1, "file3 case exists");
        comparison.jph_cases.clear();
        (suite, comparison, catalogue)
    }

    fn full_rendered_fixture() -> (
        SuiteManifest,
        crate::model::RenderedPixelComparisonPlan,
        Catalogue,
    ) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let suite = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("rendered comparison suite exists")
            .manifest
            .clone();
        let comparison = suite
            .rendered_pixel_comparison
            .clone()
            .expect("rendered comparison plan exists");
        (suite, comparison, catalogue)
    }

    fn rendered_schema() -> serde_json::Value {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/suite.schema.json"))
                .expect("suite schema is valid JSON");
        schema["properties"]["rendered_pixel_comparison"].clone()
    }

    fn rendered_schema_instance() -> serde_json::Value {
        let (_, comparison, _) = rendered_fixture();
        serde_json::to_value(comparison).expect("rendered comparison serialises as JSON")
    }

    fn changed_schema_instance(
        base: &serde_json::Value,
        update: impl FnOnce(&mut serde_json::Value),
    ) -> serde_json::Value {
        let mut changed = base.clone();
        update(&mut changed);
        changed
    }

    fn changed_rendered_comparison(
        base: &crate::model::RenderedPixelComparisonPlan,
        update: impl FnOnce(&mut crate::model::RenderedPixelComparisonPlan),
    ) -> crate::model::RenderedPixelComparisonPlan {
        let mut changed = base.clone();
        update(&mut changed);
        changed
    }

    fn bounded_schema_accepts(schema: &serde_json::Value, instance: &serde_json::Value) -> bool {
        validate_bounded_schema(schema);
        bounded_schema_accepts_prevalidated(schema, instance)
    }

    fn validate_bounded_schema(schema: &serde_json::Value) {
        let schema = schema
            .as_object()
            .expect("bounded schema node is an object");
        for (keyword, value) in schema {
            match keyword.as_str() {
                "type" => assert!(
                    value.as_str().is_some_and(|value| matches!(
                        value,
                        "object" | "array" | "string" | "integer" | "number" | "boolean"
                    )),
                    "bounded schema type must be one supported string"
                ),
                "additionalProperties" | "uniqueItems" => assert!(
                    value.is_boolean(),
                    "bounded schema {keyword} must be a boolean"
                ),
                "required" => assert!(
                    value
                        .as_array()
                        .is_some_and(|values| values.iter().all(serde_json::Value::is_string)),
                    "bounded schema required must be an array of strings"
                ),
                "properties" => {
                    let properties = value
                        .as_object()
                        .expect("bounded schema properties must be an object");
                    for property in properties.values() {
                        validate_bounded_schema(property);
                    }
                }
                "items" => {
                    value
                        .as_object()
                        .expect("bounded schema items must be an object");
                    validate_bounded_schema(value);
                }
                "minItems" | "minLength" => assert!(
                    bounded_schema_u32(value).is_some(),
                    "bounded schema {keyword} must be an unsigned 32-bit integer"
                ),
                "pattern" => {
                    let pattern = value
                        .as_str()
                        .expect("bounded schema pattern must be a string");
                    assert!(
                        bounded_pattern_is_supported(pattern),
                        "unsupported bounded schema pattern {pattern}"
                    );
                }
                "minimum" | "maximum" => assert!(
                    bounded_schema_u32(value).is_some(),
                    "bounded schema {keyword} must be an unsigned 32-bit integer"
                ),
                "const" => assert!(
                    value.is_string() || bounded_schema_u32(value).is_some(),
                    "bounded schema const must be a string or unsigned 32-bit integer"
                ),
                "enum" => assert!(
                    value.as_array().is_some_and(|values| {
                        !values.is_empty()
                            && values.iter().all(|value| {
                                value.is_string() || bounded_schema_u32(value).is_some()
                            })
                    }),
                    "bounded schema enum must list strings or unsigned 32-bit integers"
                ),
                _ => panic!("unsupported bounded schema keyword {keyword}"),
            }
        }

        let Some(expected_type) = schema.get("type").map(|value| {
            value
                .as_str()
                .expect("bounded schema type is a supported string")
        }) else {
            assert!(
                schema.len() == 1 && (schema.contains_key("const") || schema.contains_key("enum")),
                "typeless bounded schema node must contain only const or enum"
            );
            return;
        };
        let allowed_keywords: &[&str] = match expected_type {
            "object" => &[
                "type",
                "const",
                "additionalProperties",
                "required",
                "properties",
            ],
            "array" => &["type", "const", "minItems", "uniqueItems", "items"],
            "string" => &["type", "const", "minLength", "pattern"],
            "integer" | "number" => &["type", "const", "minimum", "maximum"],
            "boolean" => &["type"],
            _ => unreachable!("bounded schema type was validated above"),
        };
        for keyword in schema.keys() {
            assert!(
                allowed_keywords.contains(&keyword.as_str()),
                "bounded schema keyword {keyword} is not evaluated for type {expected_type}"
            );
        }
        if schema
            .get("uniqueItems")
            .is_some_and(|unique| unique == true)
        {
            let items = schema
                .get("items")
                .and_then(serde_json::Value::as_object)
                .expect("bounded schema uniqueItems requires an items schema");
            let members = items.get("enum").and_then(serde_json::Value::as_array);
            assert!(
                items.get("type").is_some_and(|kind| kind == "string")
                    || members.is_some_and(|members| members.iter().all(|value| value.is_string())),
                "bounded schema uniqueItems requires string items with exact equality"
            );
        }
    }

    fn bounded_schema_u32(value: &serde_json::Value) -> Option<u32> {
        value.as_u64().and_then(|value| u32::try_from(value).ok())
    }

    fn bounded_instance_u32(value: &serde_json::Value) -> Option<u32> {
        if let Some(value) = bounded_schema_u32(value) {
            return Some(value);
        }
        value.as_f64().and_then(|value| {
            (value.is_finite()
                && value >= 0.0
                && value.fract() == 0.0
                && value <= f64::from(u32::MAX))
            .then_some(value as u32)
        })
    }

    fn bounded_const_matches(expected: &serde_json::Value, instance: &serde_json::Value) -> bool {
        bounded_schema_u32(expected).map_or_else(
            || expected == instance,
            |expected| bounded_instance_u32(instance) == Some(expected),
        )
    }

    fn bounded_schema_accepts_prevalidated(
        schema: &serde_json::Value,
        instance: &serde_json::Value,
    ) -> bool {
        let schema = schema
            .as_object()
            .expect("prevalidated bounded schema node is an object");
        if schema
            .get("const")
            .is_some_and(|expected| !bounded_const_matches(expected, instance))
        {
            return false;
        }
        if schema
            .get("enum")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|values| {
                !values
                    .iter()
                    .any(|expected| bounded_const_matches(expected, instance))
            })
        {
            return false;
        }
        let Some(expected_type) = schema.get("type").and_then(serde_json::Value::as_str) else {
            return true;
        };
        match expected_type {
            "object" => {
                let Some(instance) = instance.as_object() else {
                    return false;
                };
                let properties = schema
                    .get("properties")
                    .and_then(serde_json::Value::as_object)
                    .expect("object schema has properties");
                if schema
                    .get("required")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|required| {
                        required.iter().any(|field| {
                            !instance.contains_key(
                                field.as_str().expect("required field name is a string"),
                            )
                        })
                    })
                {
                    return false;
                }
                for (field, value) in instance {
                    if let Some(field_schema) = properties.get(field) {
                        if !bounded_schema_accepts_prevalidated(field_schema, value) {
                            return false;
                        }
                    } else if schema
                        .get("additionalProperties")
                        .is_some_and(|allowed| allowed == false)
                    {
                        return false;
                    }
                }
                true
            }
            "array" => {
                let Some(instance) = instance.as_array() else {
                    return false;
                };
                if schema
                    .get("minItems")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|minimum| instance.len() < minimum as usize)
                {
                    return false;
                }
                if schema
                    .get("uniqueItems")
                    .is_some_and(|unique| unique == true)
                    && instance.iter().enumerate().any(|(index, value)| {
                        instance[index + 1..]
                            .iter()
                            .any(|candidate| candidate == value)
                    })
                {
                    return false;
                }
                let item_schema = schema.get("items").expect("array schema has items");
                instance
                    .iter()
                    .all(|value| bounded_schema_accepts_prevalidated(item_schema, value))
            }
            "string" => {
                let Some(instance) = instance.as_str() else {
                    return false;
                };
                if schema
                    .get("minLength")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|minimum| instance.chars().count() < minimum as usize)
                {
                    return false;
                }
                schema
                    .get("pattern")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|pattern| bounded_pattern_matches(pattern, instance))
            }
            "integer" => {
                let Some(value) = instance.as_f64().filter(|value| value.fract() == 0.0) else {
                    return false;
                };
                bounded_numeric_limits_accept(schema, value)
            }
            "number" => instance
                .as_f64()
                .is_some_and(|value| bounded_numeric_limits_accept(schema, value)),
            "boolean" => instance.is_boolean(),
            other => panic!("unsupported bounded schema type {other}"),
        }
    }

    fn bounded_numeric_limits_accept(
        schema: &serde_json::Map<String, serde_json::Value>,
        value: f64,
    ) -> bool {
        !schema
            .get("minimum")
            .and_then(serde_json::Value::as_f64)
            .is_some_and(|minimum| value < minimum)
            && !schema
                .get("maximum")
                .and_then(serde_json::Value::as_f64)
                .is_some_and(|maximum| value > maximum)
    }

    fn bounded_pattern_is_supported(pattern: &str) -> bool {
        matches!(
            pattern,
            r"[!-~]"
                | r"^[0-9a-f]{40}(?![\s\S])"
                | r"^(?!.*(?:^|/)\.\.(?:/|$))[a-z0-9](?:[a-z0-9./-]*[a-z0-9.-])?(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.jp2(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.tif(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.jph(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.(?:tif|pgm)(?![\s\S])"
                | r"^annex-h/extended/[a-z0-9]+(?![\s\S])"
                | r"^annex-h/jpx/[a-z0-9-]+(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.jpx(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.txt(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.j2k(?![\s\S])"
                | r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.pgx(?![\s\S])"
        )
    }

    fn bounded_pattern_matches(pattern: &str, value: &str) -> bool {
        match pattern {
            r"[!-~]" => has_ascii_graphic(value),
            r"^[0-9a-f]{40}(?![\s\S])" => {
                value.len() == 40
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            }
            r"^(?!.*(?:^|/)\.\.(?:/|$))[a-z0-9](?:[a-z0-9./-]*[a-z0-9.-])?(?![\s\S])" => {
                !value.is_empty()
                    && value
                        .bytes()
                        .next()
                        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                    && !value.ends_with('/')
                    && value.bytes().all(|byte| {
                        byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || matches!(byte, b'-' | b'/' | b'.')
                    })
                    && value.split('/').all(|component| component != "..")
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.jp2(?![\s\S])" => {
                bounded_portable_path_matches(value, ".jp2")
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.tif(?![\s\S])" => {
                bounded_portable_path_matches(value, ".tif")
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.jph(?![\s\S])" => {
                bounded_portable_path_matches(value, ".jph")
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.(?:tif|pgm)(?![\s\S])" => {
                bounded_portable_path_matches(value, ".tif")
                    || bounded_portable_path_matches(value, ".pgm")
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.jpx(?![\s\S])" => {
                bounded_portable_path_matches(value, ".jpx")
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.txt(?![\s\S])" => {
                bounded_portable_path_matches(value, ".txt")
            }
            r"^annex-h/jpx/[a-z0-9-]+(?![\s\S])" => {
                value.strip_prefix("annex-h/jpx/").is_some_and(|name| {
                    !name.is_empty()
                        && name.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                })
            }
            r"^annex-h/extended/[a-z0-9]+(?![\s\S])" => {
                value.strip_prefix("annex-h/extended/").is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                })
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.j2k(?![\s\S])" => {
                bounded_portable_path_matches(value, ".j2k")
            }
            r"^(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.pgx(?![\s\S])" => {
                bounded_portable_path_matches(value, ".pgx")
            }
            other => panic!("unsupported bounded schema pattern {other}"),
        }
    }

    fn bounded_portable_path_matches(value: &str, extension: &str) -> bool {
        value.ends_with(extension)
            && value.split('/').all(|component| {
                component
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                    && component.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                    })
            })
    }

    #[test]
    fn rejects_parent_traversal() {
        assert!(validate_relative_path("test", "../escape").is_err());
        assert!(validate_relative_path("test", "safe/path").is_ok());
    }

    #[test]
    fn formats_sha256_as_lowercase_hex() {
        assert_eq!(hex_digest(&[0x00, 0xab, 0xff]), "00abff");
    }

    #[test]
    fn tree_digest_commits_to_hash_size_and_path() {
        let assets = vec![AssetRecord {
            path: "a/file.bin".to_owned(),
            bytes: 3,
            sha256: "00aaff0000000000000000000000000000000000000000000000000000000000".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            semantics: "ignored by the byte-tree identity".to_owned(),
        }];
        assert_eq!(
            tree_sha256(&assets),
            "b471b7359e6e37530180322f745db7fb3f2c72f30fb20d055efa6e6165c8b305"
        );
    }

    #[test]
    fn rejects_duplicate_inspection_extensions() {
        let (suite, mut inspection, catalogue) = inspection_fixture();
        inspection.extensions.push(".j2k".to_owned());
        let error = validate_inspection_plan(&suite, &inspection, &catalogue.packs)
            .expect_err("duplicate extension must fail");
        assert!(error.to_string().contains("repeats extension .j2k"));
    }

    #[test]
    fn rejects_ambiguous_and_dead_inspection_classifications() {
        let (suite, mut inspection, catalogue) = inspection_fixture();
        inspection
            .classifications
            .push(inspection.classifications[0].clone());
        let error = validate_inspection_plan(&suite, &inspection, &catalogue.packs)
            .expect_err("overlapping classifications must fail");
        assert!(error.to_string().contains("matches 2 classifications"));

        let (suite, mut inspection, catalogue) = inspection_fixture();
        let mut dead = inspection.classifications[0].clone();
        dead.path = None;
        dead.path_prefix = Some("files/not-present/".to_owned());
        inspection.classifications.push(dead);
        let error = validate_inspection_plan(&suite, &inspection, &catalogue.packs)
            .expect_err("dead classification must fail");
        assert!(error.to_string().contains("matches no candidates"));
    }

    #[test]
    fn rejects_incomplete_negative_inspection_expectations() {
        let (suite, mut inspection, catalogue) = inspection_fixture();
        inspection.expected = InspectionExpectation::Reject;
        inspection.diagnostic_contains = None;
        let error = validate_inspection_plan(&suite, &inspection, &catalogue.packs)
            .expect_err("negative expectation without diagnostic must fail");
        assert!(error.to_string().contains("lacks a diagnostic"));
    }

    #[test]
    fn rejects_inspection_override_outside_selection() {
        let (suite, mut inspection, catalogue) = inspection_fixture();
        inspection.overrides.push(crate::model::InspectionOverride {
            path: "files/not-selected.txt".to_owned(),
            expected: InspectionExpectation::Reject,
            diagnostic_contains: Some("expected diagnostic".to_owned()),
        });
        let error = validate_inspection_plan(&suite, &inspection, &catalogue.packs)
            .expect_err("unselected override must fail");
        assert!(error.to_string().contains("names unselected path"));
    }

    #[test]
    fn deserialises_and_validates_annex_g_rendered_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = fs::read_to_string(root.join("suites/conformance-jpeg-2000.toml"))
            .expect("suite source is readable");
        let suite: SuiteManifest = toml::from_str(&source).expect("suite deserialises");
        assert_eq!(suite.revision, 28);
        let comparison = suite
            .rendered_pixel_comparison
            .as_ref()
            .expect("rendered comparison plan exists");
        assert_eq!(comparison.pack_id, "jpeg-2000/conformance");
        assert_eq!(comparison.standard, "ISO/IEC 15444-4:2024");
        assert_eq!(
            comparison.clauses,
            [
                "Annex G",
                "G.1",
                "G.2",
                "G.3",
                "G.4.1",
                "G.4.2",
                "G.4.3",
                "Table G.1",
                "G.4.4",
                "G.5",
                "G.5.1",
                "G.5.2"
            ]
        );
        assert_eq!(
            comparison.retrieval_commit,
            "725ecba70e5d03eff3f6ce9626bb9cb08dd4e0c7"
        );

        // Table G.1 (PDF page 49): every reference is 3-sample 8-bit sRGB
        // with a peak-error limit of 4, whatever the file's own components.
        let table_g1: [(u32, u32); 9] = [
            (768, 512),
            (480, 640),
            (480, 640),
            (768, 512),
            (768, 512),
            (768, 512),
            (480, 640),
            (700, 400),
            (768, 512),
        ];
        assert_eq!(comparison.cases.len(), table_g1.len());
        for (index, (case, (width, height))) in comparison.cases.iter().zip(table_g1).enumerate() {
            let file = index + 1;
            assert_eq!(case.id, format!("annex-g/jp2/file{file}"));
            assert_eq!(case.input, format!("files/testfiles_jp2/file{file}.jp2"));
            assert_eq!(
                case.reference,
                format!("files/reference_jp2/jp2_{file}.tif")
            );
            assert_eq!((case.width, case.height), (width, height));
            assert_eq!((case.components, case.bits_per_sample), (3, 8));
            assert_eq!(case.rendered_colour_space, RenderedColourSpace::Srgb);
            assert_eq!(
                case.reference_layout,
                RenderedReferenceLayout::TiffRgbU8Contiguous
            );
            assert_eq!(case.peak_error_limit, 4.0);
        }

        // G.5.1 and G.5.2 (PDF page 50): files 1 to 9 are transcoded JP2
        // files sharing their references; file 10 has one PGM reference per
        // codestream component.
        let jph_b_magb: [&[u8]; 9] = [
            &[11, 12],
            &[11, 12],
            &[11, 12],
            &[11, 12],
            &[11, 12],
            &[11, 15],
            &[11, 15, 19],
            &[11],
            &[11, 12],
        ];
        assert_eq!(comparison.jph_cases.len(), jph_b_magb.len() + 5);
        for (index, (case, b_magb)) in comparison.jph_cases.iter().zip(jph_b_magb).enumerate() {
            let file = index + 1;
            let jp2 = &comparison.cases[index];
            assert_eq!(case.id, format!("annex-g/jph/file{file}"));
            assert_eq!(case.reference, jp2.reference);
            assert_eq!(case.component, None);
            assert_eq!(
                (
                    case.width,
                    case.height,
                    case.components,
                    case.bits_per_sample
                ),
                (jp2.width, jp2.height, 3, 8)
            );
            assert_eq!(case.rendered_colour_space, RenderedColourSpace::Srgb);
            assert_eq!(
                case.reference_layout,
                RenderedReferenceLayout::TiffRgbU8Contiguous
            );
            assert_eq!(case.peak_error_limit, 4.0);
            assert_eq!(
                case.variants
                    .iter()
                    .map(|variant| (variant.input.clone(), variant.b_magb))
                    .collect::<Vec<_>>(),
                b_magb
                    .iter()
                    .map(|b| (format!("files/testfiles_jph/file{file}_b{b}.jph"), *b))
                    .collect::<Vec<_>>()
            );
        }
        for (component, case) in comparison.jph_cases[9..].iter().enumerate() {
            assert_eq!(case.id, format!("annex-g/jph/file10/component-{component}"));
            assert_eq!(
                case.reference,
                format!("files/reference_jph/jph_10_{component}.pgm")
            );
            assert_eq!(case.component, Some(component as u16));
            assert_eq!(
                (
                    case.width,
                    case.height,
                    case.components,
                    case.bits_per_sample
                ),
                (256, 256, 1, 8)
            );
            assert_eq!(
                case.rendered_colour_space,
                RenderedColourSpace::NoConversion
            );
            assert_eq!(case.reference_layout, RenderedReferenceLayout::PgmGreyU8);
            assert_eq!(case.peak_error_limit, 0.0);
            assert_eq!(
                case.variants
                    .iter()
                    .map(|variant| (variant.input.as_str(), variant.b_magb))
                    .collect::<Vec<_>>(),
                [
                    ("files/testfiles_jph/file10_b11.jph", 11),
                    ("files/testfiles_jph/file10_b12.jph", 12)
                ]
            );
        }
        let case = &comparison.cases[2];

        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        catalogue.check().expect("repository catalogue checks");
        let assets = &catalogue.packs["jpeg-2000/conformance"].manifest.assets;
        let input = assets
            .iter()
            .find(|asset| asset.path == case.input)
            .expect("input is locked");
        let reference = assets
            .iter()
            .find(|asset| asset.path == case.reference)
            .expect("reference is locked");
        assert_eq!(
            input.sha256,
            "fe922461d6928f9b9c86c222a133c42c19d119351400d5e8dd6a1e60db437e66"
        );
        assert_eq!(
            reference.sha256,
            "512a8827b98d71051c3cba52b96a323e879870ba90dc254016befaa1aa90dbd5"
        );
    }

    #[test]
    fn rendered_contract_schema_executes_valid_and_adversarial_instances() {
        let schema = rendered_schema();
        let valid = rendered_schema_instance();
        assert!(bounded_schema_accepts(&schema, &valid));

        let one_character_id = changed_schema_instance(&valid, |instance| {
            instance["cases"][0]["id"] = serde_json::json!("a");
        });
        validate_id("rendered-pixel case", "a")
            .expect("catalogue accepts a one-character rendered case ID");
        assert!(
            bounded_schema_accepts(&schema, &one_character_id),
            "schema must accept every one-character ID accepted by validate_id"
        );

        let model_overflow = changed_schema_instance(&valid, |instance| {
            instance["cases"][0]["width"] = serde_json::json!(4_294_967_296_u64);
        });
        serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(model_overflow)
            .expect_err("u32 model must reject overflowing geometry");

        let invalid = [
            (
                "missing required plan field",
                changed_schema_instance(&valid, |instance| {
                    instance
                        .as_object_mut()
                        .expect("plan is an object")
                        .remove("standard");
                }),
            ),
            (
                "wrong geometry type",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["width"] = serde_json::json!("480");
                }),
            ),
            (
                "wrong component constant",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["components"] = serde_json::json!(2);
                }),
            ),
            (
                "wrong colour constant",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["rendered_colour_space"] = serde_json::json!("Display P3");
                }),
            ),
            (
                "blank standard",
                changed_schema_instance(&valid, |instance| {
                    instance["standard"] = serde_json::json!(" \t\n");
                }),
            ),
            (
                "blank clause",
                changed_schema_instance(&valid, |instance| {
                    instance["clauses"][0] = serde_json::json!("   ");
                }),
            ),
            (
                "duplicate clause",
                changed_schema_instance(&valid, |instance| {
                    instance["clauses"] = serde_json::json!(["G.1", "G.1"]);
                }),
            ),
            (
                "invalid retrieval commit",
                changed_schema_instance(&valid, |instance| {
                    instance["retrieval_commit"] =
                        serde_json::json!("725ECBA70E5D03EFF3F6CE9626BB9CB08DD4E0C7");
                }),
            ),
            (
                "unsafe case ID",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["id"] = serde_json::json!("a/../b");
                }),
            ),
            (
                "zero width",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["width"] = serde_json::json!(0);
                }),
            ),
            (
                "zero height",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["height"] = serde_json::json!(0);
                }),
            ),
            (
                "u32-overflow width",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["width"] = serde_json::json!(4_294_967_296_u64);
                }),
            ),
            (
                "u32-overflow height",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["height"] = serde_json::json!(4_294_967_296_u64);
                }),
            ),
            (
                "negative peak limit",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["peak_error_limit"] = serde_json::json!(-0.1);
                }),
            ),
            (
                "unknown plan field",
                changed_schema_instance(&valid, |instance| {
                    instance
                        .as_object_mut()
                        .expect("plan is an object")
                        .insert("unknown".to_owned(), serde_json::json!(true));
                }),
            ),
            (
                "unknown case field",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]
                        .as_object_mut()
                        .expect("case is an object")
                        .insert("unknown".to_owned(), serde_json::json!(true));
                }),
            ),
            (
                "parent-traversing input",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["input"] = serde_json::json!("../file3.jp2");
                }),
            ),
            (
                "absolute input",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["input"] =
                        serde_json::json!("/files/testfiles_jp2/file3.jp2");
                }),
            ),
            (
                "Windows-absolute input",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["input"] = serde_json::json!("C:/files/file3.jp2");
                }),
            ),
            (
                "backslash input",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["input"] =
                        serde_json::json!(r"files\testfiles_jp2\file3.jp2");
                }),
            ),
            (
                "uppercase input extension",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["input"] =
                        serde_json::json!("files/testfiles_jp2/file3.JP2");
                }),
            ),
            (
                "parent-traversing reference",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["reference"] = serde_json::json!("../jp2_3.tif");
                }),
            ),
            (
                "absolute reference",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["reference"] =
                        serde_json::json!("/files/reference_jp2/jp2_3.tif");
                }),
            ),
            (
                "backslash reference",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["reference"] =
                        serde_json::json!(r"files\reference_jp2\jp2_3.tif");
                }),
            ),
            (
                "uppercase reference extension",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["reference"] =
                        serde_json::json!("files/reference_jp2/jp2_3.TIF");
                }),
            ),
        ];
        for (label, instance) in invalid {
            assert!(
                !bounded_schema_accepts(&schema, &instance),
                "schema accepted {label}"
            );
        }
    }

    #[test]
    fn rendered_integer_representations_match_schema_and_model() {
        let schema = rendered_schema();
        let valid = rendered_schema_instance();

        for (field, expected) in [
            ("width", 480_u64),
            ("height", 640),
            ("components", 3),
            ("bits_per_sample", 8),
        ] {
            assert_eq!(valid["cases"][0][field].as_u64(), Some(expected));
        }
        let integer_model =
            serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(valid.clone())
                .expect("integer tokens remain accepted by the rendered model");
        assert_eq!(
            serde_json::to_value(integer_model).expect("rendered model serialises"),
            valid
        );

        let integral_floats = changed_schema_instance(&valid, |instance| {
            instance["cases"][0]["width"] = serde_json::json!(480.0);
            instance["cases"][0]["height"] = serde_json::json!(640.0);
            instance["cases"][0]["components"] = serde_json::json!(3.0);
            instance["cases"][0]["bits_per_sample"] = serde_json::json!(8.0);
        });
        assert!(bounded_schema_accepts(&schema, &integral_floats));
        let integral_model =
            serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(integral_floats)
                .expect("integral floating tokens satisfy rendered integer fields");
        assert_eq!(
            (
                integral_model.cases[0].width,
                integral_model.cases[0].height,
                integral_model.cases[0].components,
                integral_model.cases[0].bits_per_sample,
            ),
            (480, 640, 3, 8)
        );

        let u32_maximum = changed_schema_instance(&valid, |instance| {
            instance["cases"][0]["width"] = serde_json::json!(f64::from(u32::MAX));
            instance["cases"][0]["height"] = serde_json::json!(u32::MAX);
        });
        assert!(bounded_schema_accepts(&schema, &u32_maximum));
        let maximum_model =
            serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(u32_maximum)
                .expect("u32 boundaries satisfy rendered geometry fields");
        assert_eq!(maximum_model.cases[0].width, u32::MAX);
        assert_eq!(maximum_model.cases[0].height, u32::MAX);

        let unsigned_schema = serde_json::json!({
            "type": "integer",
            "minimum": 0,
            "maximum": 4294967295_u64
        });
        assert!(bounded_schema_accepts(
            &unsigned_schema,
            &serde_json::json!(-0.0)
        ));
        for (expected, instance) in [(0_u32, -0.0), (u8::MAX.into(), f64::from(u8::MAX))] {
            assert!(bounded_schema_accepts(
                &serde_json::json!({ "const": expected }),
                &serde_json::json!(instance)
            ));
        }
        let u8_boundaries = changed_schema_instance(&valid, |instance| {
            instance["cases"][0]["width"] = serde_json::json!(-0.0);
            instance["cases"][0]["height"] = serde_json::json!(-0.0);
            instance["cases"][0]["components"] = serde_json::json!(-0.0);
            instance["cases"][0]["bits_per_sample"] = serde_json::json!(f64::from(u8::MAX));
        });
        let boundary_model =
            serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(u8_boundaries)
                .expect("unsigned boundaries are valid integer representations");
        assert_eq!(
            (
                boundary_model.cases[0].width,
                boundary_model.cases[0].height,
                boundary_model.cases[0].components,
                boundary_model.cases[0].bits_per_sample,
            ),
            (0, 0, 0, u8::MAX)
        );

        let invalid = [
            (
                "fractional u32",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["width"] = serde_json::json!(480.5);
                }),
            ),
            (
                "negative u32",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["height"] = serde_json::json!(-1.0);
                }),
            ),
            (
                "overflowing u32",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["width"] = serde_json::json!(4_294_967_296.0);
                }),
            ),
            (
                "fractional u8",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["components"] = serde_json::json!(3.5);
                }),
            ),
            (
                "negative u8",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["bits_per_sample"] = serde_json::json!(-1.0);
                }),
            ),
            (
                "overflowing u8",
                changed_schema_instance(&valid, |instance| {
                    instance["cases"][0]["components"] = serde_json::json!(256.0);
                }),
            ),
        ];
        for (label, instance) in invalid {
            assert!(
                !bounded_schema_accepts(&schema, &instance),
                "schema accepted {label}"
            );
            assert!(
                serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(instance)
                    .is_err(),
                "model accepted {label}"
            );
        }
    }

    #[test]
    fn rendered_schema_evaluator_rejects_malformed_supported_keywords() {
        let schema = rendered_schema();
        let valid = rendered_schema_instance();
        let clauses_schema = &schema["properties"]["clauses"];
        assert!(bounded_schema_accepts(
            clauses_schema,
            &serde_json::json!(["G.1", "G.2"])
        ));
        assert!(!bounded_schema_accepts(
            clauses_schema,
            &serde_json::json!(["G.1", "G.1"])
        ));
        for numeric_items in [
            serde_json::json!({ "type": "number" }),
            serde_json::json!({ "enum": ["0", 0, 1] }),
        ] {
            let numeric_unique_schema = serde_json::json!({
                "type": "array",
                "uniqueItems": true,
                "items": numeric_items
            });
            for representations in [serde_json::json!([1, 1.0]), serde_json::json!([0, -0.0])] {
                assert!(
                    std::panic::catch_unwind(|| {
                        bounded_schema_accepts(&numeric_unique_schema, &representations)
                    })
                    .is_err(),
                    "numeric representations must not enter the bounded uniqueItems evaluator"
                );
            }
        }
        let malformed = [
            (
                "type union",
                changed_schema_instance(&schema, |schema| {
                    schema["type"] = serde_json::json!(["object", "null"]);
                }),
            ),
            (
                "additionalProperties subschema",
                changed_schema_instance(&schema, |schema| {
                    schema["additionalProperties"] = serde_json::json!({});
                }),
            ),
            (
                "required with non-string member",
                changed_schema_instance(&schema, |schema| {
                    schema["required"] = serde_json::json!(["pack_id", 1]);
                }),
            ),
            (
                "non-object properties",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"] = serde_json::json!([]);
                }),
            ),
            (
                "non-object items",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"] = serde_json::json!(true);
                }),
            ),
            (
                "string minItems",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["minItems"] = serde_json::json!("1");
                }),
            ),
            (
                "string minLength",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["standard"]["minLength"] = serde_json::json!("1");
                }),
            ),
            (
                "string minimum",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["peak_error_limit"]["minimum"] =
                        serde_json::json!("0");
                }),
            ),
            (
                "string maximum",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["width"]["maximum"] =
                        serde_json::json!("4294967295");
                }),
            ),
            (
                "non-boolean uniqueItems",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["clauses"]["uniqueItems"] = serde_json::json!(1);
                }),
            ),
            (
                "unique numeric items",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["clauses"]["items"] =
                        serde_json::json!({ "type": "number" });
                }),
            ),
            (
                "unique integer items",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["clauses"]["items"] =
                        serde_json::json!({ "type": "integer" });
                }),
            ),
            (
                "unique object items",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["clauses"]["items"] =
                        serde_json::json!({ "type": "object", "properties": {} });
                }),
            ),
            (
                "non-string pattern",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["standard"]["pattern"] = serde_json::json!([]);
                }),
            ),
            (
                "unsupported string pattern",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["standard"]["pattern"] = serde_json::json!(".*");
                }),
            ),
            (
                "constraint beside typeless const",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["components"]["minimum"] =
                        serde_json::json!(4);
                }),
            ),
            (
                "pattern on integer",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["width"]["pattern"] =
                        serde_json::json!("[!-~]");
                }),
            ),
            (
                "pattern on object",
                changed_schema_instance(&schema, |schema| {
                    schema["pattern"] = serde_json::json!("[!-~]");
                }),
            ),
            (
                "required on string",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["standard"]["required"] = serde_json::json!(["ignored"]);
                }),
            ),
            (
                "minItems on object",
                changed_schema_instance(&schema, |schema| {
                    schema["minItems"] = serde_json::json!(1);
                }),
            ),
            (
                "fractional numeric limit",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["peak_error_limit"]["minimum"] =
                        serde_json::json!(0.1);
                }),
            ),
            (
                "negative numeric limit",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["peak_error_limit"]["minimum"] =
                        serde_json::json!(-1);
                }),
            ),
            (
                "imprecise numeric limit",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["width"]["maximum"] =
                        serde_json::json!(9_007_199_254_740_992_u64);
                }),
            ),
            (
                "floating-point const",
                changed_schema_instance(&schema, |schema| {
                    schema["properties"]["cases"]["items"]["properties"]["components"]["const"] =
                        serde_json::json!(3.0);
                }),
            ),
        ];

        for (label, schema) in malformed {
            let result = std::panic::catch_unwind(|| bounded_schema_accepts(&schema, &valid));
            assert!(result.is_err(), "evaluator accepted malformed {label}");
        }
    }

    #[test]
    fn rendered_schema_leaves_cross_record_relations_to_catalogue() {
        let schema = rendered_schema();
        let valid = rendered_schema_instance();

        let duplicate_identity = changed_schema_instance(&valid, |instance| {
            let mut second = instance["cases"][0].clone();
            second["input"] = serde_json::json!("files/testfiles_jp2/file4.jp2");
            second["reference"] = serde_json::json!("files/reference_jp2/jp2_4.tif");
            instance["cases"]
                .as_array_mut()
                .expect("cases is an array")
                .push(second);
        });
        assert!(bounded_schema_accepts(&schema, &duplicate_identity));

        let duplicate_input = changed_schema_instance(&valid, |instance| {
            let mut second = instance["cases"][0].clone();
            second["id"] = serde_json::json!("annex-g/jp2/file4");
            second["reference"] = serde_json::json!("files/reference_jp2/jp2_4.tif");
            instance["cases"]
                .as_array_mut()
                .expect("cases is an array")
                .push(second);
        });
        assert!(bounded_schema_accepts(&schema, &duplicate_input));

        let duplicate_reference = changed_schema_instance(&valid, |instance| {
            let mut second = instance["cases"][0].clone();
            second["id"] = serde_json::json!("annex-g/jp2/file4");
            second["input"] = serde_json::json!("files/testfiles_jp2/file4.jp2");
            instance["cases"]
                .as_array_mut()
                .expect("cases is an array")
                .push(second);
        });
        assert!(bounded_schema_accepts(&schema, &duplicate_reference));

        let (suite, comparison, catalogue) = rendered_fixture();
        let mut duplicate_identity = comparison.clone();
        let mut second = comparison.cases[0].clone();
        second.input = "files/testfiles_jp2/file4.jp2".to_owned();
        second.reference = "files/reference_jp2/jp2_4.tif".to_owned();
        duplicate_identity.cases.push(second);
        let error =
            validate_rendered_pixel_comparison_plan(&suite, &duplicate_identity, &catalogue.packs)
                .expect_err("catalogue must reject a repeated case ID");
        assert!(error.to_string().contains("repeats rendered-pixel case ID"));

        let mut duplicate_input = comparison.clone();
        let mut second = comparison.cases[0].clone();
        second.id = "annex-g/jp2/file4".to_owned();
        second.reference = "files/reference_jp2/jp2_4.tif".to_owned();
        duplicate_input.cases.push(second);
        let error =
            validate_rendered_pixel_comparison_plan(&suite, &duplicate_input, &catalogue.packs)
                .expect_err("catalogue must reject a repeated input");
        assert!(error.to_string().contains("repeats rendered-pixel input"));

        let mut duplicate_reference = comparison;
        let mut second = duplicate_reference.cases[0].clone();
        second.id = "annex-g/jp2/file4".to_owned();
        second.input = "files/testfiles_jp2/file4.jp2".to_owned();
        duplicate_reference.cases.push(second);
        let error =
            validate_rendered_pixel_comparison_plan(&suite, &duplicate_reference, &catalogue.packs)
                .expect_err("catalogue must reject a repeated reference");
        assert!(
            error
                .to_string()
                .contains("repeats rendered-pixel reference")
        );
    }

    #[test]
    fn rejects_missing_or_unlocked_rendered_pack() {
        let (suite, mut comparison, catalogue) = rendered_fixture();
        comparison.pack_id = "jpeg-2000/missing".to_owned();
        let error = validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("unselected pack must fail");
        assert!(error.to_string().contains("names unselected pack"));

        let (mut suite, mut comparison, catalogue) = rendered_fixture();
        comparison.pack_id = "jpeg-2000/missing".to_owned();
        suite.packs.push(crate::model::SuitePack {
            id: comparison.pack_id.clone(),
            version: "1".to_owned(),
            required: true,
        });
        let error = validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("missing catalogue pack must fail");
        assert!(error.to_string().contains("disappeared from catalogue"));

        let (suite, comparison, mut catalogue) = rendered_fixture();
        catalogue
            .packs
            .get_mut("jpeg-2000/conformance")
            .expect("pack exists")
            .manifest
            .review_state = ReviewState::Reviewed;
        let error = validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("unlocked pack must fail");
        assert!(error.to_string().contains("requires locked pack"));
    }

    #[test]
    fn rendered_authority_requires_ascii_graphic_across_schema_and_catalogue() {
        let schema = rendered_schema();
        let valid = rendered_schema_instance();
        let (suite, comparison, catalogue) = rendered_fixture();
        assert!(has_ascii_graphic(&comparison.standard));
        assert!(
            comparison
                .clauses
                .iter()
                .all(|clause| has_ascii_graphic(clause))
        );

        let surrounded = "\u{85}\u{feff}ISO/IEC 15444-4:2024\u{a0}\u{2003}";
        let surrounded_clause = "\u{85}\u{feff}Annex G\u{a0}\u{2003}";
        let surrounded_schema = changed_schema_instance(&valid, |instance| {
            instance["standard"] = serde_json::json!(surrounded);
            instance["clauses"][0] = serde_json::json!(surrounded_clause);
        });
        assert!(bounded_schema_accepts(&schema, &surrounded_schema));
        let surrounded_catalogue = changed_rendered_comparison(&comparison, |comparison| {
            comparison.standard = surrounded.to_owned();
            comparison.clauses[0] = surrounded_clause.to_owned();
        });
        validate_rendered_pixel_comparison_plan(&suite, &surrounded_catalogue, &catalogue.packs)
            .expect("surrounding Unicode is permitted around ASCII graphic authority text");

        for authority in [" \t\r\n", "\u{85}", "\u{feff}", "\u{a0}", "\u{2003}"] {
            assert!(!has_ascii_graphic(authority));

            let invalid_standard = changed_schema_instance(&valid, |instance| {
                instance["standard"] = serde_json::json!(authority);
            });
            assert!(!bounded_schema_accepts(&schema, &invalid_standard));
            let invalid_clause = changed_schema_instance(&valid, |instance| {
                instance["clauses"][0] = serde_json::json!(authority);
            });
            assert!(!bounded_schema_accepts(&schema, &invalid_clause));

            for invalid in [
                changed_rendered_comparison(&comparison, |comparison| {
                    comparison.standard = authority.to_owned();
                }),
                changed_rendered_comparison(&comparison, |comparison| {
                    comparison.clauses[0] = authority.to_owned();
                }),
            ] {
                let error =
                    validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
                        .expect_err("authority without an ASCII graphic byte must fail");
                assert!(error.to_string().contains("incomplete rendered-pixel"));
            }
        }
    }

    #[test]
    fn rejects_absent_or_unsafe_rendered_paths() {
        let (suite, comparison, catalogue) = rendered_fixture();
        for (input, reference) in [
            ("files/missing.jp2", comparison.cases[0].reference.as_str()),
            (comparison.cases[0].input.as_str(), "files/missing.tif"),
        ] {
            let mut invalid = comparison.clone();
            invalid.cases[0].input = input.to_owned();
            invalid.cases[0].reference = reference.to_owned();
            let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
                .expect_err("absent inventory path must fail");
            assert!(
                error
                    .to_string()
                    .contains("absent from the locked inventory")
            );
        }

        for (input, reference) in [
            ("../file3.jp2", comparison.cases[0].reference.as_str()),
            (comparison.cases[0].input.as_str(), "/tmp/jp2_3.tif"),
        ] {
            let mut invalid = comparison.clone();
            invalid.cases[0].input = input.to_owned();
            invalid.cases[0].reference = reference.to_owned();
            let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
                .expect_err("unsafe path must fail");
            assert!(
                error.to_string().contains("unsafe traversal")
                    || error.to_string().contains("non-empty relative path")
            );
        }
    }

    #[test]
    fn rejects_duplicate_or_same_rendered_paths_and_cases() {
        let (suite, comparison, catalogue) = rendered_fixture();

        let mut invalid = comparison.clone();
        invalid.cases.push(invalid.cases[0].clone());
        let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
            .expect_err("duplicate case ID must fail");
        assert!(error.to_string().contains("repeats rendered-pixel case ID"));

        let mut invalid = comparison.clone();
        let mut second = invalid.cases[0].clone();
        second.id = "annex-g/jp2/file4".to_owned();
        second.reference = "files/reference_jp2/jp2_4.tif".to_owned();
        invalid.cases.push(second);
        let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
            .expect_err("duplicate input must fail");
        assert!(error.to_string().contains("repeats rendered-pixel input"));

        let mut invalid = comparison.clone();
        let mut second = invalid.cases[0].clone();
        second.id = "annex-g/jp2/file4".to_owned();
        second.input = "files/testfiles_jp2/file4.jp2".to_owned();
        invalid.cases.push(second);
        let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
            .expect_err("duplicate reference must fail");
        assert!(
            error
                .to_string()
                .contains("repeats rendered-pixel reference")
        );

        let mut invalid = comparison;
        invalid.cases[0].reference = invalid.cases[0].input.clone();
        let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
            .expect_err("same input and reference must fail");
        assert!(
            error
                .to_string()
                .contains("one path as input and reference")
        );
    }

    #[test]
    fn rejects_wrong_rendered_extensions_or_inventory_media_types() {
        let (suite, comparison, catalogue) = rendered_fixture();
        for (input, reference) in [
            (
                "files/testfiles_jph/file1_b11.jph",
                comparison.cases[0].reference.as_str(),
            ),
            (
                comparison.cases[0].input.as_str(),
                "files/reference_class0_profile0/c0p0_01.pgx",
            ),
        ] {
            let mut invalid = comparison.clone();
            invalid.cases[0].input = input.to_owned();
            invalid.cases[0].reference = reference.to_owned();
            let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
                .expect_err("wrong extension must fail");
            assert!(
                error
                    .to_string()
                    .contains("requires a .jp2 input and .tif reference")
            );
        }

        for path in [
            comparison.cases[0].input.as_str(),
            comparison.cases[0].reference.as_str(),
        ] {
            let (suite, comparison, mut catalogue) = rendered_fixture();
            catalogue
                .packs
                .get_mut("jpeg-2000/conformance")
                .expect("pack exists")
                .manifest
                .assets
                .iter_mut()
                .find(|asset| asset.path == path)
                .expect("asset exists")
                .media_type = "application/octet-stream".to_owned();
            let error =
                validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
                    .expect_err("wrong inventory media type must fail");
            assert!(error.to_string().contains("inventory media type"));
        }
    }

    #[test]
    fn rejects_wrong_rendered_shape_and_error_limits() {
        let (suite, comparison, catalogue) = rendered_fixture();
        for (width, height, components, bits_per_sample) in [
            (0, 640, 3, 8),
            (480, 0, 3, 8),
            (480, 640, 2, 8),
            (480, 640, 3, 16),
        ] {
            let mut invalid = comparison.clone();
            let case = &mut invalid.cases[0];
            (
                case.width,
                case.height,
                case.components,
                case.bits_per_sample,
            ) = (width, height, components, bits_per_sample);
            let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
                .expect_err("unsupported shape must fail");
            assert!(error.to_string().contains("unsupported full-frame shape"));
        }

        for limit in [-0.1, f64::INFINITY, f64::NAN] {
            let mut invalid = comparison.clone();
            invalid.cases[0].peak_error_limit = limit;
            let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
                .expect_err("negative or non-finite limit must fail");
            assert!(error.to_string().contains("error limit"));
        }
    }

    #[test]
    fn rejects_wrong_rendered_colour_layout_and_unknown_fields_during_deserialisation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = fs::read_to_string(root.join("suites/conformance-jpeg-2000.toml"))
            .expect("suite source is readable");
        for invalid in [
            source.replacen(
                "rendered_colour_space = \"sRGB\"",
                "rendered_colour_space = \"Display P3\"",
                1,
            ),
            source.replacen(
                "reference_layout = \"tiff-rgb-u8-contiguous\"",
                "reference_layout = \"tiff-planar\"",
                1,
            ),
            source.replacen(
                "[rendered_pixel_comparison]\n",
                "[rendered_pixel_comparison]\nunknown_plan_field = true\n",
                1,
            ),
            source.replacen(
                "[[rendered_pixel_comparison.cases]]\n",
                "[[rendered_pixel_comparison.cases]]\nunknown_case_field = true\n",
                1,
            ),
        ] {
            toml::from_str::<SuiteManifest>(&invalid)
                .expect_err("invalid rendered contract must not deserialise");
        }
    }

    #[test]
    fn rendered_contract_preserves_native_and_derived_set_plans() {
        let (suite, _, catalogue) = rendered_fixture();
        let decoded = suite
            .decoded_pixel_comparison
            .as_ref()
            .expect("native comparison plan remains present");
        assert_eq!(decoded.cases.len(), 20 + 35 + 17 + 6);
        assert_eq!(decoded.choice_groups.len(), 3);
        assert_eq!(decoded.derived_sets.len(), 4);
        assert_eq!(decoded.derived_sets[0].cases.len(), 18);
        validate_decoded_pixel_comparison_plan(&suite, decoded, &catalogue.packs)
            .expect("native and derived-set contracts remain valid");
    }

    #[test]
    fn rendered_contract_binds_every_annex_g_test_file_and_reference() {
        let (_, comparison, catalogue) = full_rendered_fixture();
        let assets = &catalogue.packs["jpeg-2000/conformance"].manifest.assets;
        let locked = |prefix: &str, extension: &str| {
            assets
                .iter()
                .map(|asset| asset.path.as_str())
                .filter(|path| path.starts_with(prefix) && path.ends_with(extension))
                .collect::<BTreeSet<_>>()
        };
        let jp2_inputs = comparison
            .cases
            .iter()
            .map(|case| case.input.as_str())
            .collect::<BTreeSet<_>>();
        let jp2_references = comparison
            .cases
            .iter()
            .map(|case| case.reference.as_str())
            .collect::<BTreeSet<_>>();
        let jph_inputs = comparison
            .jph_cases
            .iter()
            .flat_map(|case| case.variants.iter().map(|variant| variant.input.as_str()))
            .collect::<BTreeSet<_>>();
        let jph_references = comparison
            .jph_cases
            .iter()
            .map(|case| case.reference.as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(jp2_inputs, locked("files/testfiles_jp2/", ".jp2"));
        assert_eq!(jp2_references, locked("files/reference_jp2/", ".tif"));
        assert_eq!(jph_inputs, locked("files/testfiles_jph/", ".jph"));
        assert_eq!(jph_inputs.len(), 20);
        assert_eq!(
            jph_references
                .iter()
                .copied()
                .filter(|path| path.starts_with("files/reference_jph/"))
                .collect::<BTreeSet<_>>(),
            locked("files/reference_jph/", ".pgm")
        );
        assert!(
            jph_references
                .iter()
                .all(|path| jp2_references.contains(path) || path.ends_with(".pgm"))
        );
        // The supporting create and transcode scripts are not test files.
        assert!(
            assets
                .iter()
                .filter(|asset| asset.path.starts_with("files/testfiles_jph/"))
                .all(|asset| asset.path.ends_with(".jph") || asset.media_type == "text/plain")
        );
    }

    #[test]
    fn jph_variant_selection_uses_the_greatest_b_magb_within_the_claim() {
        let (_, comparison, _) = full_rendered_fixture();
        let file7 = comparison
            .jph_cases
            .iter()
            .find(|case| case.id == "annex-g/jph/file7")
            .expect("file7 JPH case exists");
        assert!(file7.select_variant(10).is_none());
        assert_eq!(file7.select_variant(11).expect("B11").b_magb, 11);
        assert_eq!(file7.select_variant(14).expect("B11").b_magb, 11);
        assert_eq!(file7.select_variant(15).expect("B15").b_magb, 15);
        assert_eq!(file7.select_variant(18).expect("B15").b_magb, 15);
        assert_eq!(file7.select_variant(u8::MAX).expect("B19").b_magb, 19);
    }

    fn jph_fixture() -> (
        SuiteManifest,
        crate::model::RenderedPixelComparisonPlan,
        Catalogue,
    ) {
        let (suite, comparison, catalogue) = full_rendered_fixture();
        validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("repository rendered plan is valid");
        (suite, comparison, catalogue)
    }

    fn assert_jph_rejected(
        update: impl FnOnce(&mut crate::model::RenderedPixelComparisonPlan),
        expected: &str,
    ) {
        let (suite, comparison, catalogue) = jph_fixture();
        let invalid = changed_rendered_comparison(&comparison, update);
        let error = validate_rendered_pixel_comparison_plan(&suite, &invalid, &catalogue.packs)
            .expect_err("invalid rendered contract must fail");
        assert!(
            error.to_string().contains(expected),
            "{error} does not contain {expected}"
        );
    }

    #[test]
    fn rejects_rendered_ids_outside_their_file_format_or_component() {
        assert_jph_rejected(
            |comparison| comparison.cases[0].id = "annex-g/jph/file1".to_owned(),
            "must begin with annex-g/jp2/",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[0].id = "annex-g/jp2/file1-jph".to_owned(),
            "must begin with annex-g/jph/",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[9].id = "annex-g/jph/file10/component-1".to_owned(),
            "ID does not match its component",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[9].component = None,
            "ID does not match its component",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[0].id = "annex-g/jph/file1/component-0".to_owned(),
            "ID does not match its component",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[1].id = comparison.cases[0].id.clone(),
            "must begin with annex-g/jph/",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[1].id = comparison.jph_cases[0].id.clone(),
            "repeats rendered-pixel case ID",
        );
    }

    #[test]
    fn rejects_jph_references_outside_their_shape() {
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[1].reference = comparison.jph_cases[0].reference.clone()
            },
            "repeats rendered-pixel JPH reference",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[0].reference = "files/missing.tif".to_owned(),
            "absent from the locked inventory",
        );
        let shape = "unsupported shape, colour, layout, reference type, or error limit";
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].reference = "files/reference_jph/jph_10_0.pgm".to_owned();
                comparison.jph_cases[9].reference = "files/reference_jp2/jp2_1.tif".to_owned();
            },
            shape,
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[9].reference = "files/reference_jpx/float.tif".to_owned()
            },
            shape,
        );
        assert_jph_rejected(|comparison| comparison.jph_cases[0].components = 1, shape);
        assert_jph_rejected(|comparison| comparison.jph_cases[9].components = 3, shape);
        assert_jph_rejected(
            |comparison| comparison.jph_cases[9].bits_per_sample = 16,
            shape,
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].rendered_colour_space = RenderedColourSpace::NoConversion
            },
            shape,
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[9].reference_layout =
                    RenderedReferenceLayout::TiffRgbU8Contiguous
            },
            shape,
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[9].component = Some(MAX_CODESTREAM_COMPONENTS);
                comparison.jph_cases[9].id =
                    format!("annex-g/jph/file10/component-{MAX_CODESTREAM_COMPONENTS}");
            },
            shape,
        );
        assert_jph_rejected(|comparison| comparison.jph_cases[9].width = 0, shape);
        for limit in [-0.1, f64::INFINITY, f64::NAN] {
            assert_jph_rejected(
                |comparison| comparison.jph_cases[9].peak_error_limit = limit,
                shape,
            );
        }
        for path in [
            "files/reference_jph/jph_10_0.pgm",
            "files/reference_jp2/jp2_1.tif",
        ] {
            let (suite, comparison, mut catalogue) = jph_fixture();
            catalogue
                .packs
                .get_mut("jpeg-2000/conformance")
                .expect("pack exists")
                .manifest
                .assets
                .iter_mut()
                .find(|asset| asset.path == path)
                .expect("asset exists")
                .media_type = "application/octet-stream".to_owned();
            let mut jph_only = comparison;
            jph_only.cases.clear();
            jph_only.cases.push(
                rendered_fixture()
                    .1
                    .cases
                    .into_iter()
                    .next()
                    .expect("file3 case"),
            );
            let error =
                validate_rendered_pixel_comparison_plan(&suite, &jph_only, &catalogue.packs)
                    .expect_err("wrong reference media type must fail");
            assert!(error.to_string().contains(shape), "{error}");
        }
    }

    #[test]
    fn jph_cases_sharing_a_jp2_reference_keep_its_contract() {
        let differs = "differs from the JP2 case sharing its reference";
        assert_jph_rejected(
            |comparison| comparison.jph_cases[0].peak_error_limit = 3.0,
            differs,
        );
        assert_jph_rejected(|comparison| comparison.jph_cases[0].width = 769, differs);
        assert_jph_rejected(|comparison| comparison.cases[0].height = 513, differs);
        // Without the JP2 case the JPH limit stands on its own.
        let (suite, mut comparison, catalogue) = jph_fixture();
        comparison.cases.remove(0);
        comparison.jph_cases[0].peak_error_limit = 3.0;
        validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("an unshared JPH reference carries its own limit");
    }

    #[test]
    fn rejects_malformed_jph_variants() {
        assert_jph_rejected(
            |comparison| comparison.jph_cases[0].variants.clear(),
            "has no B_MAGB variants",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[0].variants.reverse(),
            "strictly increasing B_MAGB",
        );
        assert_jph_rejected(
            |comparison| comparison.jph_cases[0].variants[1].b_magb = 11,
            "strictly increasing B_MAGB",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].variants[0].input = "files/missing.jph".to_owned();
            },
            "absent from the locked inventory",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].variants[0].input = "../file1_b11.jph".to_owned();
            },
            "unsafe traversal",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].variants[0].input =
                    comparison.jph_cases[0].reference.clone();
            },
            "one path as input and reference",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].variants[0].input =
                    "files/testfiles_jp2/file1.jp2".to_owned();
            },
            "is not a JPH file",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].variants[0].input =
                    "files/testfiles_jph/create_10".to_owned();
            },
            "is not a JPH file",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[1].variants[0].input =
                    comparison.jph_cases[0].variants[0].input.clone();
            },
            "repeats rendered-pixel JPH input",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[10].component = Some(0);
                comparison.jph_cases[10].id = "annex-g/jph/file10/component-0b".to_owned();
            },
            "ID does not match its component",
        );
        assert_jph_rejected(
            |comparison| {
                let mut duplicate = comparison.jph_cases[9].clone();
                duplicate.id = "annex-g/jph/file10-copy/component-0".to_owned();
                duplicate.reference = "files/reference_jph/jph_10_4.pgm".to_owned();
                comparison.jph_cases.pop();
                comparison.jph_cases.push(duplicate);
            },
            "repeats rendered-pixel JPH input",
        );
        assert_jph_rejected(
            |comparison| {
                comparison.jph_cases[0].variants[0].input =
                    "files/testfiles_jph/file10_b11.jph".to_owned();
            },
            "repeats rendered-pixel JPH input",
        );
    }

    #[test]
    fn rendered_inputs_must_match_their_inspection_format() {
        let (mut suite, comparison, catalogue) = jph_fixture();
        let inspection = suite.inspection.as_mut().expect("inspection plan exists");
        for classification in &mut inspection.classifications {
            if classification.path_prefix.as_deref() == Some("files/testfiles_jp2/") {
                classification.format = InspectionFormat::Jph;
            }
        }
        let error = validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("JP2 input classified as JPH must fail");
        assert!(error.to_string().contains("not classified as JP2"));

        let (mut suite, comparison, catalogue) = jph_fixture();
        let inspection = suite.inspection.as_mut().expect("inspection plan exists");
        for classification in &mut inspection.classifications {
            if classification.path_prefix.as_deref() == Some("files/testfiles_jph/") {
                classification.format = InspectionFormat::Jp2;
            }
        }
        let error = validate_rendered_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("JPH input classified as JP2 must fail");
        assert!(error.to_string().contains("is not a JPH file"));
    }

    #[test]
    fn jph_schema_accepts_the_repository_plan_and_rejects_malformed_cases() {
        let schema = rendered_schema();
        let (_, comparison, _) = full_rendered_fixture();
        let valid = serde_json::to_value(&comparison).expect("rendered plan serialises");
        assert!(bounded_schema_accepts(&schema, &valid));
        assert_eq!(
            serde_json::to_value(
                serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(valid.clone())
                    .expect("serialised plan deserialises")
            )
            .expect("rendered plan serialises"),
            valid
        );
        assert!(valid["jph_cases"][0].get("component").is_none());
        assert_eq!(valid["jph_cases"][9]["component"], serde_json::json!(0));

        let integral_component = changed_schema_instance(&valid, |instance| {
            instance["jph_cases"][9]["component"] = serde_json::json!(0.0);
        });
        assert!(bounded_schema_accepts(&schema, &integral_component));
        serde_json::from_value::<crate::model::RenderedPixelComparisonPlan>(integral_component)
            .expect("integral floating component is accepted by the model");

        let invalid = [
            (
                "empty JPH cases",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"] = serde_json::json!([]);
                }),
            ),
            (
                "missing variants",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]
                        .as_object_mut()
                        .expect("case is an object")
                        .remove("variants");
                }),
            ),
            (
                "empty variants",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]["variants"] = serde_json::json!([]);
                }),
            ),
            (
                "JP2 variant input",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]["variants"][0]["input"] =
                        serde_json::json!("files/testfiles_jp2/file1.jp2");
                }),
            ),
            (
                "PGX reference",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][9]["reference"] =
                        serde_json::json!("files/reference_class0_profile0/c0p0_01.pgx");
                }),
            ),
            (
                "unknown colour",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]["rendered_colour_space"] =
                        serde_json::json!("Display P3");
                }),
            ),
            (
                "unknown layout",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][9]["reference_layout"] =
                        serde_json::json!("pgm-grey-u16");
                }),
            ),
            (
                "two components",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]["components"] = serde_json::json!(2);
                }),
            ),
            (
                "component beyond Csiz",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][9]["component"] = serde_json::json!(16_384);
                }),
            ),
            (
                "fractional component",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][9]["component"] = serde_json::json!(0.5);
                }),
            ),
            (
                "B_MAGB beyond u8",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]["variants"][0]["b_magb"] = serde_json::json!(256);
                }),
            ),
            (
                "unknown variant field",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]["variants"][0]["coding_mode"] =
                        serde_json::json!("ht");
                }),
            ),
            (
                "unknown case field",
                changed_schema_instance(&valid, |instance| {
                    instance["jph_cases"][0]["mean_squared_error_limit"] = serde_json::json!(0);
                }),
            ),
        ];
        for (label, instance) in invalid {
            assert!(
                !bounded_schema_accepts(&schema, &instance),
                "schema accepted {label}"
            );
        }
    }

    #[test]
    fn rejects_malformed_jph_cases_during_deserialisation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = fs::read_to_string(root.join("suites/conformance-jpeg-2000.toml"))
            .expect("suite source is readable");
        for invalid in [
            source.replacen(
                "rendered_colour_space = \"none\"",
                "rendered_colour_space = \"None\"",
                1,
            ),
            source.replacen(
                "reference_layout = \"pgm-grey-u8\"",
                "reference_layout = \"pgm\"",
                1,
            ),
            source.replacen("component = 0\n", "component = 65536\n", 1),
            source.replacen("component = 0\n", "component = -1\n", 1),
            source.replacen("b_magb = 11\n", "b_magb = 256\n", 1),
            source.replacen(
                "[[rendered_pixel_comparison.jph_cases]]\n",
                "[[rendered_pixel_comparison.jph_cases]]\nunknown_case_field = true\n",
                1,
            ),
            source.replacen(
                "[[rendered_pixel_comparison.jph_cases.variants]]\n",
                "[[rendered_pixel_comparison.jph_cases.variants]]\nunknown_variant_field = true\n",
                1,
            ),
        ] {
            assert_ne!(invalid, source, "mutation applies");
            toml::from_str::<SuiteManifest>(&invalid)
                .expect_err("invalid JPH contract must not deserialise");
        }
    }

    #[test]
    fn rejects_invalid_decoded_pixel_contracts() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let suite = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .clone();
        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");

        comparison.cases[0].reference = "files/not-in-inventory.pgx".to_owned();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("missing reference must fail");
        assert!(
            error
                .to_string()
                .contains("absent from the locked inventory")
        );

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.cases[0].mean_squared_error_limit = f64::INFINITY;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("non-finite limit must fail");
        assert!(error.to_string().contains("unsupported geometry"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.choice_groups[0].minimum_passing_alternatives = 0;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("choice group must require a passing alternative");
        assert!(error.to_string().contains("pass requirement"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.choice_groups[0].minimum_passing_alternatives = 3;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("choice group cannot require more passes than alternatives");
        assert!(error.to_string().contains("pass requirement"));

        let comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("scalar cases support five reduction levels");

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison
            .cases
            .iter_mut()
            .find(|case| case.id == "annex-c/class0-profile0/p0-04")
            .expect("P0.04 scalar case exists")
            .resolution_reduction = 5;
        validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("scalar cases admit five reduction levels");
        comparison
            .cases
            .iter_mut()
            .find(|case| case.id == "annex-c/class0-profile0/p0-04")
            .expect("P0.04 scalar case exists")
            .resolution_reduction = 6;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("scalar cases remain bounded to five reduction levels");
        assert!(error.to_string().contains("unsupported geometry"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.choice_groups[0].alternatives[0].resolution_reduction = 5;
        validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("choice alternatives admit five reduction levels");
        comparison.choice_groups[0].alternatives[0].resolution_reduction = 6;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("choice alternatives remain bounded to five reduction levels");
        assert!(error.to_string().contains("unsupported geometry"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.choice_groups[0].alternatives[1].id =
            comparison.choice_groups[0].alternatives[0].id.clone();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("choice group alternative IDs must be unique");
        assert!(error.to_string().contains("repeats alternative ID"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.choice_groups[0].alternatives[1].reference = comparison.choice_groups[0]
            .alternatives[0]
            .reference
            .clone();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("decoded-pixel references must be unique");
        assert!(
            error
                .to_string()
                .contains("repeats decoded-pixel reference")
        );
    }

    fn decoded_fixture() -> (
        SuiteManifest,
        crate::model::DecodedPixelComparisonPlan,
        Catalogue,
    ) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let suite = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .clone();
        let comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        (suite, comparison, catalogue)
    }

    #[test]
    fn records_every_case_with_its_compliance_class_and_profile() {
        let (_, comparison, _) = decoded_fixture();
        for (id, class, profile) in comparison
            .cases
            .iter()
            .map(|case| (&case.id, case.compliance_class, case.profile))
            .chain(
                comparison
                    .choice_groups
                    .iter()
                    .map(|group| (&group.id, group.compliance_class, group.profile)),
            )
        {
            let expected = if id.starts_with("annex-c/class0-profile0/p0-") {
                (DecodedPixelComplianceClass::Class0, 0)
            } else if id.starts_with("annex-c/class0-profile1/p1-") {
                (DecodedPixelComplianceClass::Class0, 1)
            } else if id.starts_with("annex-c/class1-profile0/p0-") {
                (DecodedPixelComplianceClass::Class1, 0)
            } else if id.starts_with("annex-c/class1-profile1/p1-") {
                (DecodedPixelComplianceClass::Class1, 1)
            } else if id.starts_with("annex-c/class1hf-profile1/hifi-") {
                (DecodedPixelComplianceClass::Class1Hf, 1)
            } else {
                panic!("unexpected decoded-pixel record {id}");
            };
            assert_eq!((class, profile), expected, "{id}");
        }
    }

    #[test]
    fn records_class0_profile1_table_c4_contract() {
        let (_, comparison, _) = decoded_fixture();
        // ISO/IEC 15444-4:2024 Table C.4: codestream, reference, reduction, width,
        // height, peak and MSE. Signedness is not tabulated; each codestream's SIZ
        // and PGX header declare unsigned 8-bit-referenced component zero.
        let expected = [
            ("01", 0, 61, 99, 0, 0.0),
            ("02", 3, 80, 60, 35, 74.0),
            ("03", 3, 128, 128, 28, 18.8),
            ("05", 4, 32, 32, 128, 16384.0),
            ("06", 1, 6, 6, 128, 16384.0),
            ("07", 0, 2, 12, 0, 0.0),
        ];
        let profile1 = comparison
            .cases
            .iter()
            .filter(|case| {
                case.compliance_class == DecodedPixelComplianceClass::Class0 && case.profile == 1
            })
            .collect::<Vec<_>>();
        assert_eq!(profile1.len(), expected.len());
        for (number, reduction, width, height, peak, mse) in expected {
            let id = format!("annex-c/class0-profile1/p1-{number}");
            let case = profile1
                .iter()
                .find(|case| case.id == id)
                .unwrap_or_else(|| panic!("{id} is recorded"));
            assert_eq!(case.compliance_class, DecodedPixelComplianceClass::Class0);
            assert_eq!(
                case.input,
                format!("files/codestreams_profile1/p1_{number}.j2k")
            );
            assert_eq!(
                case.reference,
                format!("files/reference_class0_profile1/c0p1_{number}.pgx")
            );
            assert_eq!(case.component, 0);
            assert!(!case.output_window);
            assert_eq!((case.output_origin_x, case.output_origin_y), (0, 0));
            assert_eq!(case.resolution_reduction, reduction);
            assert_eq!((case.width, case.height), (width, height));
            assert_eq!((case.bits_per_sample, case.signed), (8, false));
            assert_eq!(case.peak_error_limit, peak);
            assert_eq!(case.mean_squared_error_limit.to_bits(), f64::to_bits(mse));
        }

        let group = comparison
            .choice_groups
            .iter()
            .find(|group| group.id == "annex-c/class0-profile1/p1-04")
            .expect("P1.04 choice group is recorded");
        assert_eq!(group.compliance_class, DecodedPixelComplianceClass::Class0);
        assert_eq!(group.profile, 1);
        assert_eq!(group.input, "files/codestreams_profile1/p1_04.j2k");
        assert_eq!(group.minimum_passing_alternatives, 1);
        let alternatives = group
            .alternatives
            .iter()
            .map(|alternative| {
                (
                    alternative.id.as_str(),
                    alternative.reference.as_str(),
                    alternative.component,
                    alternative.resolution_reduction,
                    alternative.output_origin_x,
                    alternative.output_origin_y,
                    alternative.width,
                    alternative.height,
                    alternative.bits_per_sample,
                    alternative.signed,
                    alternative.peak_error_limit,
                    alternative.mean_squared_error_limit.to_bits(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            alternatives,
            [
                (
                    "full-resolution-window",
                    "files/reference_class0_profile1/c0p1_04r0.pgx",
                    0,
                    0,
                    0,
                    0,
                    128,
                    128,
                    8,
                    false,
                    2,
                    0.55_f64.to_bits(),
                ),
                (
                    "three-level-reduced",
                    "files/reference_class0_profile1/c0p1_04r3.pgx",
                    0,
                    3,
                    0,
                    0,
                    128,
                    128,
                    8,
                    false,
                    128,
                    2042.0_f64.to_bits(),
                ),
            ]
        );
    }

    /// ISO/IEC 15444-4:2024 Tables C.6 and C.7 (PDF pages 37 and 38): one Class 1 record per
    /// listed reference component, as (codestream, component, reduction, signed, depth, width,
    /// height, peak, MSE). Table C.7 has no signedness column; every Profile-1 component is
    /// unsigned in its SIZ segment and PGX header. Table C.6 prints 149 as the height of
    /// `c1p0_14-0.pgx`; SIZ, the PGX header and Table C.1's 13 x 13 two-level reduction all give 49.
    #[allow(clippy::type_complexity)]
    const CLASS1_EXPECTED: [(u8, &[(&str, u16, u8, bool, u8, u32, u32, u64, f64)]); 2] = [
        (
            0,
            &[
                ("01", 0, 0, false, 8, 128, 128, 0, 0.0),
                ("02", 0, 0, false, 8, 64, 126, 0, 0.0),
                ("03", 0, 0, true, 4, 256, 256, 0, 0.0),
                ("04", 0, 0, false, 8, 640, 480, 5, 0.776),
                ("04", 1, 0, false, 8, 640, 480, 4, 0.626),
                ("04", 2, 0, false, 8, 640, 480, 6, 1.070),
                ("05", 0, 0, false, 8, 1024, 1024, 2, 0.319),
                ("05", 1, 0, false, 8, 1024, 1024, 2, 0.323),
                ("05", 2, 0, false, 8, 512, 512, 2, 0.317),
                ("05", 3, 0, false, 8, 512, 512, 0, 0.0),
                ("06", 0, 0, false, 12, 513, 129, 635, 11287.0),
                ("06", 1, 0, false, 12, 257, 129, 403, 6124.0),
                ("06", 2, 0, false, 12, 513, 65, 378, 3968.0),
                ("06", 3, 0, false, 12, 257, 65, 0, 0.0),
                ("07", 0, 0, true, 12, 2048, 2048, 0, 0.0),
                ("07", 1, 0, true, 12, 2048, 2048, 0, 0.0),
                ("07", 2, 0, true, 12, 2048, 2048, 0, 0.0),
                ("08", 0, 1, true, 12, 257, 1536, 0, 0.0),
                ("08", 1, 1, true, 12, 257, 1536, 0, 0.0),
                ("08", 2, 1, true, 12, 257, 1536, 0, 0.0),
                ("09", 0, 0, false, 8, 17, 37, 0, 0.0),
                ("10", 0, 0, false, 8, 64, 64, 0, 0.0),
                ("10", 1, 0, false, 8, 64, 64, 0, 0.0),
                ("10", 2, 0, false, 8, 64, 64, 0, 0.0),
                ("11", 0, 0, false, 8, 128, 1, 0, 0.0),
                ("12", 0, 0, false, 8, 3, 5, 0, 0.0),
                ("13", 0, 0, false, 8, 1, 1, 0, 0.0),
                ("13", 1, 0, false, 8, 1, 1, 0, 0.0),
                ("13", 2, 0, false, 8, 1, 1, 0, 0.0),
                ("13", 3, 0, false, 8, 1, 1, 0, 0.0),
                ("14", 0, 0, false, 8, 49, 49, 0, 0.0),
                ("14", 1, 0, false, 8, 49, 49, 0, 0.0),
                ("14", 2, 0, false, 8, 49, 49, 0, 0.0),
                ("15", 0, 0, true, 4, 256, 256, 0, 0.0),
                ("16", 0, 0, false, 8, 128, 128, 0, 0.0),
            ],
        ),
        (
            1,
            &[
                ("01", 0, 0, false, 8, 61, 99, 0, 0.0),
                ("02", 0, 0, false, 8, 640, 480, 5, 0.765),
                ("02", 1, 0, false, 8, 640, 480, 4, 0.616),
                ("02", 2, 0, false, 8, 640, 480, 6, 1.051),
                ("03", 0, 0, false, 8, 1024, 1024, 2, 0.311),
                ("03", 1, 0, false, 8, 1024, 1024, 2, 0.280),
                ("03", 2, 0, false, 8, 512, 512, 1, 0.267),
                ("03", 3, 0, false, 8, 512, 512, 0, 0.0),
                ("04", 0, 0, false, 12, 1024, 1024, 624, 3080.0),
                ("05", 0, 0, false, 8, 512, 512, 40, 8.458),
                ("05", 1, 0, false, 8, 512, 512, 40, 9.716),
                ("05", 2, 0, false, 8, 512, 512, 40, 10.154),
                ("06", 0, 0, false, 8, 12, 12, 2, 0.600),
                ("06", 1, 0, false, 8, 12, 12, 2, 0.600),
                ("06", 2, 0, false, 8, 12, 12, 2, 0.600),
                ("07", 0, 0, false, 8, 2, 12, 0, 0.0),
                ("07", 1, 0, false, 8, 8, 12, 0, 0.0),
            ],
        ),
    ];

    #[test]
    fn records_class1_tables_c6_and_c7_contract() {
        let (suite, comparison, catalogue) = decoded_fixture();
        validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("the recorded plan validates");
        for (profile, rows) in CLASS1_EXPECTED {
            let recorded = comparison
                .cases
                .iter()
                .filter(|case| {
                    case.compliance_class == DecodedPixelComplianceClass::Class1
                        && case.profile == profile
                })
                .collect::<Vec<_>>();
            assert_eq!(recorded.len(), rows.len(), "Class 1 Profile-{profile}");
            for &(number, component, reduction, signed, depth, width, height, peak, mse) in rows {
                let id = format!(
                    "annex-c/class1-profile{profile}/p{profile}-{number}/component-{component}"
                );
                let case = recorded
                    .iter()
                    .find(|case| case.id == id)
                    .unwrap_or_else(|| panic!("{id} is recorded"));
                assert_eq!(
                    case.input,
                    format!("files/codestreams_profile{profile}/p{profile}_{number}.j2k")
                );
                assert_eq!(
                    case.reference,
                    format!(
                        "files/reference_class1_profile{profile}/c1p{profile}_{number}-{component}.pgx"
                    )
                );
                assert_eq!(case.component, component, "{id}");
                assert!(!case.output_window, "{id}");
                assert_eq!((case.output_origin_x, case.output_origin_y), (0, 0), "{id}");
                assert_eq!(case.resolution_reduction, reduction, "{id}");
                assert_eq!((case.width, case.height), (width, height), "{id}");
                assert_eq!((case.bits_per_sample, case.signed), (depth, signed), "{id}");
                assert_eq!(case.peak_error_limit, peak, "{id}");
                assert_eq!(
                    case.mean_squared_error_limit.to_bits(),
                    mse.to_bits(),
                    "{id}"
                );
            }
        }
    }

    #[test]
    fn binds_every_class1_reference_in_the_locked_inventory_once() {
        let (_, comparison, catalogue) = decoded_fixture();
        let pack = &catalogue.packs[&comparison.pack_id].manifest;
        for profile in [0_u8, 1] {
            let directory = format!("files/reference_class1_profile{profile}/");
            let inventory = pack
                .assets
                .iter()
                .map(|asset| asset.path.as_str())
                .filter(|path| path.starts_with(&directory))
                .collect::<BTreeSet<_>>();
            let mut bound = BTreeMap::<&str, usize>::new();
            for case in &comparison.cases {
                if case.compliance_class == DecodedPixelComplianceClass::Class1
                    && case.profile == profile
                {
                    *bound.entry(case.reference.as_str()).or_default() += 1;
                }
            }
            assert_eq!(
                inventory.len(),
                [35, 17][usize::from(profile)],
                "Class 1 Profile-{profile} reference count"
            );
            assert_eq!(
                bound.keys().copied().collect::<BTreeSet<_>>(),
                inventory,
                "every Class 1 Profile-{profile} reference is bound"
            );
            assert!(bound.values().all(|&count| count == 1));
        }
    }

    /// ISO/IEC 15444-4:2024 C.2.5 to C.2.5.3 and Table C.8 (PDF pages 38 and 39), as
    /// (codestream, decoder, component, peak, MSE). Every reference is 12-bit, 128 x 128 and
    /// unreduced. Table C.8 has no signedness column; both codestreams' SIZ segments and the
    /// PGX headers declare unsigned components. Both codestreams share the `hifi_02` references.
    const CLASS1HF_EXPECTED: [(&str, DecodedPixelDecoder, u16, u64, f64); 6] = [
        ("p1", DecodedPixelDecoder::J2k, 0, 43, 80.0),
        ("p1", DecodedPixelDecoder::J2k, 1, 33, 62.0),
        ("p1", DecodedPixelDecoder::J2k, 2, 38, 72.0),
        ("ht1", DecodedPixelDecoder::Htj2k, 0, 47, 82.0),
        ("ht1", DecodedPixelDecoder::Htj2k, 1, 36, 65.0),
        ("ht1", DecodedPixelDecoder::Htj2k, 2, 42, 86.0),
    ];

    #[test]
    fn records_class1hf_table_c8_contract() {
        let (suite, comparison, catalogue) = decoded_fixture();
        validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("the recorded plan validates");
        let recorded = comparison
            .cases
            .iter()
            .filter(|case| case.compliance_class == DecodedPixelComplianceClass::Class1Hf)
            .collect::<Vec<_>>();
        assert_eq!(recorded.len(), CLASS1HF_EXPECTED.len());
        for (codestream, decoder, component, peak, mse) in CLASS1HF_EXPECTED {
            let id =
                format!("annex-c/class1hf-profile1/hifi-{codestream}-02/component-{component}");
            let case = recorded
                .iter()
                .find(|case| case.id == id)
                .unwrap_or_else(|| panic!("{id} is recorded"));
            assert_eq!((case.profile, case.decoder), (1, decoder), "{id}");
            assert_eq!(
                case.input,
                format!("files/codestreams_hifi/hifi_{codestream}_02.j2k")
            );
            assert_eq!(
                case.reference,
                format!("files/reference_class1HF_profile1/hifi_02-{component}.pgx")
            );
            assert_eq!(case.component, component, "{id}");
            assert!(!case.output_window, "{id}");
            assert_eq!((case.output_origin_x, case.output_origin_y), (0, 0), "{id}");
            assert_eq!(case.resolution_reduction, 0, "{id}");
            assert_eq!((case.width, case.height), (128, 128), "{id}");
            assert_eq!((case.bits_per_sample, case.signed), (12, false), "{id}");
            assert_eq!(case.peak_error_limit, peak, "{id}");
            assert_eq!(
                case.mean_squared_error_limit.to_bits(),
                mse.to_bits(),
                "{id}"
            );
        }
        assert!(
            comparison
                .cases
                .iter()
                .filter(|case| case.compliance_class != DecodedPixelComplianceClass::Class1Hf)
                .all(|case| case.decoder == DecodedPixelDecoder::J2k)
        );
        assert!(
            comparison
                .choice_groups
                .iter()
                .all(|group| group.decoder == DecodedPixelDecoder::J2k)
        );
    }

    #[test]
    fn binds_every_class1hf_reference_once_per_decoder() {
        let (_, comparison, catalogue) = decoded_fixture();
        let inventory = catalogue.packs[&comparison.pack_id]
            .manifest
            .assets
            .iter()
            .map(|asset| asset.path.as_str())
            .filter(|path| path.starts_with("files/reference_class1HF_profile1/"))
            .collect::<BTreeSet<_>>();
        assert_eq!(inventory.len(), 3, "Class 1HF reference count");
        for decoder in [DecodedPixelDecoder::J2k, DecodedPixelDecoder::Htj2k] {
            let mut bound = BTreeMap::<&str, usize>::new();
            for case in &comparison.cases {
                if case.compliance_class == DecodedPixelComplianceClass::Class1Hf
                    && case.decoder == decoder
                {
                    *bound.entry(case.reference.as_str()).or_default() += 1;
                }
            }
            assert_eq!(
                bound.keys().copied().collect::<BTreeSet<_>>(),
                inventory,
                "every Class 1HF reference is bound for {decoder:?}"
            );
            assert!(bound.values().all(|&count| count == 1));
        }
    }

    #[test]
    fn rejects_misassigned_decoders_and_references_repeated_for_one_decoder() {
        let (suite, base, catalogue) = decoded_fixture();
        let reject = |update: &dyn Fn(&mut crate::model::DecodedPixelComparisonPlan),
                      expected: &str| {
            let mut comparison = base.clone();
            update(&mut comparison);
            let error =
                validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
                    .expect_err("misassigned decoder or repeated reference must fail");
            assert!(
                error.to_string().contains(expected),
                "{error} does not contain {expected}"
            );
        };
        let case = |comparison: &mut crate::model::DecodedPixelComparisonPlan, id: &str| -> usize {
            comparison
                .cases
                .iter()
                .position(|case| case.id == id)
                .unwrap_or_else(|| panic!("{id} is recorded"))
        };
        let outside = "assigns an HTJ2K decoder outside Class 1HF";
        let format = "decoder does not match the inspection format";

        reject(
            &|comparison| {
                let index = case(comparison, "annex-c/class1-profile1/p1-02/component-0");
                comparison.cases[index].decoder = DecodedPixelDecoder::Htj2k;
            },
            outside,
        );
        reject(
            &|comparison| {
                let index = case(comparison, "annex-c/class0-profile0/p0-01");
                comparison.cases[index].decoder = DecodedPixelDecoder::Htj2k;
            },
            outside,
        );
        reject(
            &|comparison| {
                comparison.choice_groups[0].decoder = DecodedPixelDecoder::Htj2k;
            },
            outside,
        );
        reject(
            &|comparison| {
                let index = case(
                    comparison,
                    "annex-c/class1hf-profile1/hifi-ht1-02/component-0",
                );
                comparison.cases[index].decoder = DecodedPixelDecoder::J2k;
            },
            format,
        );
        reject(
            &|comparison| {
                let index = case(
                    comparison,
                    "annex-c/class1hf-profile1/hifi-p1-02/component-1",
                );
                comparison.cases[index].decoder = DecodedPixelDecoder::Htj2k;
            },
            format,
        );
        reject(
            &|comparison| {
                let index = case(
                    comparison,
                    "annex-c/class1hf-profile1/hifi-ht1-02/component-1",
                );
                comparison.cases[index].reference =
                    "files/reference_class1HF_profile1/hifi_02-0.pgx".to_owned();
            },
            "repeats decoded-pixel reference files/reference_class1HF_profile1/hifi_02-0.pgx outside one Class 1HF J2K and HTJ2K pair",
        );
        reject(
            &|comparison| {
                let index = case(comparison, "annex-c/class1-profile1/p1-02/component-1");
                comparison.cases[index].reference =
                    "files/reference_class1_profile1/c1p1_02-0.pgx".to_owned();
            },
            "outside one Class 1HF J2K and HTJ2K pair",
        );
        // Different decoders may share a reference only within the Class 1HF pair.
        reject(
            &|comparison| {
                let index = case(
                    comparison,
                    "annex-c/class1hf-profile1/hifi-ht1-02/component-0",
                );
                comparison.cases[index].reference =
                    "files/reference_class1_profile1/c1p1_02-0.pgx".to_owned();
            },
            "repeats decoded-pixel reference files/reference_class1_profile1/c1p1_02-0.pgx outside one Class 1HF J2K and HTJ2K pair",
        );

        let mut unclassified = suite.clone();
        unclassified
            .inspection
            .as_mut()
            .expect("suite has an inspection plan")
            .classifications
            .retain(|classification| {
                classification.path.as_deref() != Some("files/codestreams_hifi/hifi_ht1_02.j2k")
            });
        let error = validate_decoded_pixel_comparison_plan(&unclassified, &base, &catalogue.packs)
            .expect_err("an unclassified input has no owned format");
        assert!(error.to_string().contains(format), "{error}");
    }

    #[test]
    fn admits_class1_records_that_reuse_class0_inputs() {
        let (suite, mut comparison, catalogue) = decoded_fixture();
        let input_of = |id: &str| {
            comparison
                .cases
                .iter()
                .find(|case| case.id == id)
                .unwrap_or_else(|| panic!("{id} is recorded"))
                .input
                .clone()
        };
        assert_eq!(
            input_of("annex-c/class1-profile0/p0-04/component-0"),
            input_of("annex-c/class0-profile0/p0-04")
        );
        assert_eq!(
            input_of("annex-c/class1-profile1/p1-04/component-0"),
            "files/codestreams_profile1/p1_04.j2k"
        );

        let mut repeated = comparison
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class1-profile0/p0-04/component-1")
            .expect("P0.04 Class 1 component 1 is recorded")
            .clone();
        repeated.id = "annex-c/class1-profile0/p0-04-again/component-1".to_owned();
        comparison.cases.push(repeated);
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("one class cannot bind an input component twice");
        assert!(
            error
                .to_string()
                .contains("for one compliance class and component")
        );
    }

    #[test]
    fn rejects_class1_records_whose_id_does_not_name_their_component() {
        let (suite, base, catalogue) = decoded_fixture();
        for (id, component) in [
            ("annex-c/class1-profile0/p0-04/component-2", 1),
            ("annex-c/class1-profile0/p0-04/component-01", 1),
            ("annex-c/class1-profile0/p0-04", 1),
            ("annex-c/class1-profile0/component-1", 1),
            ("annex-c/class1-profile0/p0-04/c1", 1),
        ] {
            let mut comparison = base.clone();
            let case = comparison
                .cases
                .iter_mut()
                .find(|case| case.id == "annex-c/class1-profile0/p0-04/component-1")
                .expect("P0.04 Class 1 component 1 is recorded");
            case.id = id.to_owned();
            case.component = component;
            let error =
                validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
                    .expect_err("Class 1 ID must end with its component");
            assert!(
                error
                    .to_string()
                    .contains("does not end with its component"),
                "{id}: {error}"
            );
        }
    }

    #[test]
    fn rejects_malformed_compliance_class_and_profile_identities() {
        let (suite, base, catalogue) = decoded_fixture();
        let reject = |update: &dyn Fn(&mut crate::model::DecodedPixelComparisonPlan),
                      expected: &str| {
            let mut comparison = base.clone();
            update(&mut comparison);
            let error =
                validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
                    .expect_err("malformed identity must fail");
            assert!(
                error.to_string().contains(expected),
                "{error} does not contain {expected}"
            );
        };
        let p1_01 = |comparison: &mut crate::model::DecodedPixelComparisonPlan| -> usize {
            comparison
                .cases
                .iter()
                .position(|case| case.id == "annex-c/class0-profile1/p1-01")
                .expect("P1.01 exists")
        };
        let undefined = "does not identify a defined Part 4 compliance class and profile";

        reject(
            &|comparison| {
                let index = p1_01(comparison);
                comparison.cases[index].profile = 0;
            },
            undefined,
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                comparison.cases[index].compliance_class = DecodedPixelComplianceClass::Class1;
            },
            undefined,
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                comparison.cases[index].profile = 2;
                comparison.cases[index].id = "annex-c/class0-profile2/p1-01".to_owned();
            },
            undefined,
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                comparison.cases[index].compliance_class = DecodedPixelComplianceClass::Class1Hf;
                comparison.cases[index].profile = 0;
                comparison.cases[index].id = "annex-c/class1hf-profile0/p1-01".to_owned();
            },
            undefined,
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                comparison.cases[index].id = "annex-c/class0-profile1".to_owned();
            },
            undefined,
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                comparison.cases[index].id = "class0-profile1/p1-01".to_owned();
            },
            undefined,
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                comparison.cases[index].component = 1;
            },
            "component other than the first for Class 0",
        );
        let p1_04 = |comparison: &mut crate::model::DecodedPixelComparisonPlan| -> usize {
            comparison
                .choice_groups
                .iter()
                .position(|group| group.id == "annex-c/class0-profile1/p1-04")
                .expect("P1.04 exists")
        };
        reject(
            &|comparison| {
                let index = p1_04(comparison);
                comparison.choice_groups[index].alternatives[1].component = 1;
            },
            "component other than the first for Class 0",
        );
        reject(
            &|comparison| {
                let index = p1_04(comparison);
                let group = &mut comparison.choice_groups[index];
                group.compliance_class = DecodedPixelComplianceClass::Class1;
                group.id = "annex-c/class1-profile1/p1-04".to_owned();
            },
            "is not a Class 0 alternative-reference group",
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                let mut moved = comparison.cases[index].clone();
                moved.id = "annex-c/class1-profile0/p1-01/component-0".to_owned();
                moved.compliance_class = DecodedPixelComplianceClass::Class1;
                moved.profile = 0;
                moved.reference = "files/reference_class1_profile1/c1p1_01-0.pgx".to_owned();
                comparison.cases.push(moved);
            },
            "to more than one profile",
        );
        reject(
            &|comparison| {
                let index = p1_01(comparison);
                let mut repeated = comparison.cases[index].clone();
                repeated.id = "annex-c/class0-profile1/p1-01-again".to_owned();
                repeated.reference = "files/reference_class1_profile1/c1p1_01-0.pgx".to_owned();
                comparison.cases.push(repeated);
            },
            "for one compliance class and component",
        );
    }

    #[test]
    fn decoded_identity_fields_reject_unknown_values_during_deserialisation() {
        let suite = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../suites/conformance-jpeg-2000.toml"),
        )
        .expect("suite is readable");
        let first = "compliance_class = \"0\"\nprofile = 0\n";
        assert!(suite.contains(first));
        for replacement in [
            "compliance_class = 0\nprofile = 0\n",
            "compliance_class = \"2\"\nprofile = 0\n",
            "compliance_class = \"1hf\"\nprofile = 0\n",
            "profile = 0\n",
            "compliance_class = \"0\"\n",
        ] {
            let invalid = suite.replacen(first, replacement, 1);
            toml::from_str::<SuiteManifest>(&invalid)
                .expect_err("invalid decoded identity must not deserialise");
        }
        let decoder = "profile = 0\ndecoder = \"J2K\"\n";
        assert!(suite.contains(decoder));
        for replacement in [
            "profile = 0\n",
            "profile = 0\ndecoder = \"j2k\"\n",
            "profile = 0\ndecoder = \"HT\"\n",
        ] {
            let invalid = suite.replacen(decoder, replacement, 1);
            toml::from_str::<SuiteManifest>(&invalid)
                .expect_err("invalid decoder must not deserialise");
        }
    }

    #[test]
    fn records_p0_03_window_and_resolution_choices() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let group = plan
            .choice_groups
            .iter()
            .find(|group| group.id == "annex-c/class0-profile0/p0-03")
            .expect("P0.03 choice group exists");
        assert_eq!(group.minimum_passing_alternatives, 1);
        assert_eq!(group.alternatives.len(), 2);
        assert_eq!(
            group
                .alternatives
                .iter()
                .map(|alternative| (
                    alternative.resolution_reduction,
                    alternative.output_origin_x,
                    alternative.output_origin_y,
                    alternative.width,
                    alternative.height,
                ))
                .collect::<Vec<_>>(),
            vec![(0, 0, 0, 128, 128), (1, 0, 0, 128, 128)]
        );
    }

    #[test]
    fn records_p0_14_reduced_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-14")
            .expect("P0.14 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_14.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_14.pgx"
        );
        assert_eq!(case.component, 0);
        assert_eq!(case.resolution_reduction, 2);
        assert_eq!((case.width, case.height), (13, 13));
        assert_eq!(case.bits_per_sample, 8);
        assert!(!case.signed);
        assert_eq!(case.peak_error_limit, 0);
        assert_eq!(case.mean_squared_error_limit, 0.0);
    }

    #[test]
    fn records_p0_09_reduced_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-09")
            .expect("P0.09 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_09.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_09.pgx"
        );
        assert_eq!(case.component, 0);
        assert_eq!(case.resolution_reduction, 2);
        assert_eq!((case.width, case.height), (5, 10));
        assert_eq!(case.bits_per_sample, 8);
        assert!(!case.signed);
        assert_eq!(case.peak_error_limit, 4);
        assert_eq!(case.mean_squared_error_limit, 1.47);
    }

    #[test]
    fn records_p0_04_reduced_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-04")
            .expect("P0.04 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_04.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_04.pgx"
        );
        assert_eq!(case.component, 0);
        assert_eq!(case.resolution_reduction, 3);
        assert_eq!((case.width, case.height), (80, 60));
        assert_eq!(case.bits_per_sample, 8);
        assert!(!case.signed);
        assert_eq!(case.peak_error_limit, 33);
        assert_eq!(case.mean_squared_error_limit, 55.8);
    }

    #[test]
    fn records_p0_05_reduced_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-05")
            .expect("P0.05 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_05.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_05.pgx"
        );
        assert_eq!(case.component, 0);
        assert_eq!(case.resolution_reduction, 3);
        assert_eq!((case.width, case.height), (128, 128));
        assert_eq!(case.bits_per_sample, 8);
        assert!(!case.signed);
        assert_eq!(case.peak_error_limit, 54);
        assert_eq!(case.mean_squared_error_limit, 68.0);
    }

    #[test]
    fn records_p0_06_reduced_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-06")
            .expect("P0.06 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_06.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_06.pgx"
        );
        assert_eq!(case.component, 0);
        assert_eq!(case.resolution_reduction, 3);
        assert_eq!((case.width, case.height), (65, 17));
        assert_eq!(case.bits_per_sample, 8);
        assert!(!case.signed);
        assert_eq!(case.peak_error_limit, 109);
        assert_eq!(case.mean_squared_error_limit, 743.0);
    }

    #[test]
    fn records_p0_07_scalar_output_window_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-07")
            .expect("P0.07 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_07.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_07.pgx"
        );
        assert_eq!(case.component, 0);
        assert!(case.output_window);
        assert_eq!((case.output_origin_x, case.output_origin_y), (0, 0));
        assert_eq!(case.resolution_reduction, 0);
        assert_eq!((case.width, case.height), (128, 128));
        assert_eq!(case.bits_per_sample, 8);
        assert!(case.signed);
        assert_eq!(case.peak_error_limit, 10);
        assert_eq!(case.mean_squared_error_limit, 0.34);
    }

    #[test]
    fn records_p0_08_reduction_five_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-08")
            .expect("P0.08 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_08.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_08.pgx"
        );
        assert_eq!(case.component, 0);
        assert!(!case.output_window);
        assert_eq!((case.output_origin_x, case.output_origin_y), (0, 0));
        assert_eq!(case.resolution_reduction, 5);
        assert_eq!((case.width, case.height), (17, 96));
        assert_eq!(case.bits_per_sample, 8);
        assert!(case.signed);
        assert_eq!(case.peak_error_limit, 7);
        assert_eq!(case.mean_squared_error_limit, 6.72);
    }

    #[test]
    fn records_p0_10_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-10")
            .expect("P0.10 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_10.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_10.pgx"
        );
        assert_eq!(case.component, 0);
        assert!(!case.output_window);
        assert_eq!((case.output_origin_x, case.output_origin_y), (0, 0));
        assert_eq!(case.resolution_reduction, 0);
        assert_eq!((case.width, case.height), (64, 64));
        assert_eq!(case.bits_per_sample, 8);
        assert!(!case.signed);
        assert_eq!(case.peak_error_limit, 10);
        assert_eq!(case.mean_squared_error_limit, 2.84);
    }

    #[test]
    fn records_p0_13_scalar_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let case = plan
            .cases
            .iter()
            .find(|case| case.id == "annex-c/class0-profile0/p0-13")
            .expect("P0.13 scalar case exists");
        assert_eq!(case.input, "files/codestreams_profile0/p0_13.j2k");
        assert_eq!(
            case.reference,
            "files/reference_class0_profile0/c0p0_13.pgx"
        );
        assert_eq!(case.component, 0);
        assert!(!case.output_window);
        assert_eq!((case.output_origin_x, case.output_origin_y), (0, 0));
        assert_eq!(case.resolution_reduction, 0);
        assert_eq!((case.width, case.height), (1, 1));
        assert_eq!(case.bits_per_sample, 8);
        assert!(!case.signed);
        assert_eq!(case.peak_error_limit, 0);
        assert_eq!(case.mean_squared_error_limit, 0.0);
    }

    #[test]
    fn records_p0_15_window_and_resolution_choices() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        let group = plan
            .choice_groups
            .iter()
            .find(|group| group.id == "annex-c/class0-profile0/p0-15")
            .expect("P0.15 choice group exists");
        assert_eq!(group.input, "files/codestreams_profile0/p0_15.j2k");
        assert_eq!(group.minimum_passing_alternatives, 1);
        assert_eq!(
            group
                .alternatives
                .iter()
                .map(|alternative| (
                    alternative.id.as_str(),
                    alternative.reference.as_str(),
                    alternative.component,
                    alternative.resolution_reduction,
                    alternative.output_origin_x,
                    alternative.output_origin_y,
                    alternative.width,
                    alternative.height,
                    alternative.bits_per_sample,
                    alternative.signed,
                    alternative.peak_error_limit,
                    alternative.mean_squared_error_limit,
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    "full-resolution-window",
                    "files/reference_class0_profile0/c0p0_15r0.pgx",
                    0,
                    0,
                    0,
                    0,
                    128,
                    128,
                    4,
                    true,
                    0,
                    0.0,
                ),
                (
                    "one-level-reduced",
                    "files/reference_class0_profile0/c0p0_15r1.pgx",
                    0,
                    1,
                    0,
                    0,
                    128,
                    128,
                    4,
                    true,
                    0,
                    0.0,
                ),
            ]
        );
    }

    #[test]
    fn records_and_selects_all_ds0_profile0_case_points() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let plan = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .decoded_pixel_comparison
            .as_ref()
            .expect("comparison plan exists");
        assert_eq!(plan.derived_sets.len(), 4);
        let derived_set = &plan.derived_sets[0];
        assert_eq!(derived_set.id, DecodedPixelDerivedSetId::Ds0);
        assert_eq!(derived_set.profile, 0);
        assert_eq!(
            derived_set.compliance_class,
            DecodedPixelComplianceClass::Class0
        );
        assert_eq!(derived_set.cases.len(), 18);
        assert_eq!(
            derived_set
                .cases
                .iter()
                .map(|case| case.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "annex-c/class0-profile0/ds0-htonly/p0-01",
                "annex-c/class0-profile0/ds0-htonly/p0-02",
                "annex-c/class0-profile0/ds0-htonly/p0-03",
                "annex-c/class0-profile0/ds0-htonly/p0-04",
                "annex-c/class0-profile0/ds0-htonly/p0-05",
                "annex-c/class0-profile0/ds0-htonly/p0-06",
                "annex-c/class0-profile0/ds0-htmix/p0-06",
                "annex-c/class0-profile0/ds0-htonly/p0-07",
                "annex-c/class0-profile0/ds0-htonly/p0-08",
                "annex-c/class0-profile0/ds0-htonly/p0-09",
                "annex-c/class0-profile0/ds0-htonly/p0-10",
                "annex-c/class0-profile0/ds0-htonly/p0-11",
                "annex-c/class0-profile0/ds0-htonly/p0-12",
                "annex-c/class0-profile0/ds0-htonly/p0-13",
                "annex-c/class0-profile0/ds0-htonly/p0-14",
                "annex-c/class0-profile0/ds0-htonly/p0-15",
                "annex-c/class0-profile0/ds0-htmix/p0-15",
                "annex-c/class0-profile0/ds0-htonly/p0-16",
            ]
        );
        assert_eq!(
            derived_set
                .cases
                .iter()
                .map(|case| case.variants.len())
                .sum::<usize>(),
            30
        );
        let derived_cases = derived_set
            .cases
            .iter()
            .map(|case| (case.id.as_str(), case))
            .collect::<BTreeMap<_, _>>();

        let p0_02_b11 = &derived_cases["annex-c/class0-profile0/ds0-htonly/p0-02"].variants[0]
            .component_limits[0];
        assert_eq!(
            (
                p0_02_b11.peak_error_limit,
                p0_02_b11.mean_squared_error_limit
            ),
            (1, 0.001)
        );
        let p0_03_b11 = &derived_cases["annex-c/class0-profile0/ds0-htonly/p0-03"].variants[0]
            .alternative_limits;
        assert!(p0_03_b11.iter().all(|limits| {
            limits.peak_error_limit == 17 && limits.mean_squared_error_limit == 0.15
        }));
        let p0_04_b11 = &derived_cases["annex-c/class0-profile0/ds0-htonly/p0-04"].variants[0]
            .component_limits[0];
        assert_eq!(
            (
                p0_04_b11.peak_error_limit,
                p0_04_b11.mean_squared_error_limit
            ),
            (35, 55.9)
        );

        let p0_06 = derived_cases["annex-c/class0-profile0/ds0-htonly/p0-06"];
        assert!(p0_06.select_variant(10).is_none());
        assert_eq!(p0_06.select_variant(11).expect("B11 selected").b_magb, 11);
        assert_eq!(p0_06.select_variant(14).expect("B11 selected").b_magb, 11);
        assert_eq!(p0_06.select_variant(15).expect("B15 selected").b_magb, 15);
        assert_eq!(p0_06.select_variant(17).expect("B15 selected").b_magb, 15);
        assert_eq!(p0_06.select_variant(18).expect("B18 selected").b_magb, 18);
        assert_eq!(
            p0_06.select_variant(u8::MAX).expect("B18 selected").b_magb,
            18
        );
        let b11_limits = &p0_06.variants[0].component_limits[0];
        assert_eq!(b11_limits.peak_error_limit, 266);
        assert_eq!(b11_limits.mean_squared_error_limit, 1035.96875);

        let p0_07 = derived_cases["annex-c/class0-profile0/ds0-htonly/p0-07"];
        assert_eq!(
            p0_07
                .variants
                .iter()
                .map(|variant| {
                    let limits = &variant.component_limits[0];
                    (
                        variant.b_magb,
                        limits.peak_error_limit,
                        limits.mean_squared_error_limit,
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                (11, 13, 0.43765625),
                (15, 11, 0.34029296875),
                (16, 10, 0.34),
            ]
        );
        let p0_08 = derived_cases["annex-c/class0-profile0/ds0-htonly/p0-08"];
        assert_eq!(
            p0_08
                .variants
                .iter()
                .map(|variant| {
                    let limits = &variant.component_limits[0];
                    (
                        variant.b_magb,
                        limits.peak_error_limit,
                        limits.mean_squared_error_limit,
                    )
                })
                .collect::<Vec<_>>(),
            vec![(11, 10, 6.89578125), (15, 7, 6.72), (16, 7, 6.72)]
        );

        let p0_15_htonly = derived_cases["annex-c/class0-profile0/ds0-htonly/p0-15"];
        assert!(
            p0_15_htonly.variants[0]
                .alternative_limits
                .iter()
                .all(|limits| {
                    limits.peak_error_limit == 17 && limits.mean_squared_error_limit == 0.15
                })
        );
        let p0_15_htmix = derived_cases["annex-c/class0-profile0/ds0-htmix/p0-15"];
        assert!(p0_15_htmix.select_variant(7).is_none());
        let selected = p0_15_htmix.select_variant(18).expect("B8 selected");
        assert_eq!(selected.b_magb, 8);
        assert_eq!(selected.alternative_limits.len(), 2);
        assert!(selected.alternative_limits.iter().all(|limits| {
            limits.peak_error_limit == 0 && limits.mean_squared_error_limit == 0.0
        }));
    }

    #[test]
    fn rejects_invalid_ds0_derived_set_contracts() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let suite = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .clone();

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].profile = 1;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("DS0 Profile-1 contract must fail");
        assert!(
            error
                .to_string()
                .contains("unsupported derived-set identity")
        );

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[1].variants.reverse();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("descending B_MAGB variants must fail");
        assert!(error.to_string().contains("canonical"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0]
            .cases
            .iter_mut()
            .find(|case| case.id == "annex-c/class0-profile0/ds0-htonly/p0-06")
            .expect("P0.06 exists")
            .variants
            .pop();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("removing the highest B_MAGB variant must fail");
        assert!(error.to_string().contains("canonical DS0 variant matrix"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        let p0_06 = comparison.derived_sets[0]
            .cases
            .iter_mut()
            .find(|case| case.id == "annex-c/class0-profile0/ds0-htonly/p0-06")
            .expect("P0.06 exists");
        p0_06
            .variants
            .push(p0_06.variants.last().expect("P0.06 has variants").clone());
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("adding a DS0 variant must fail");
        assert!(error.to_string().contains("canonical DS0 variant matrix"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[1].variants[1].b_magb = 13;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("changing a canonical B_MAGB variant must fail");
        assert!(error.to_string().contains("canonical mode"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[1].variants[0].input =
            "files/htj2k_bsets_profile0/p0_02_bset/ds0_ht_02_b12.j2k".to_owned();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("a locked but non-canonical variant path must fail");
        assert!(error.to_string().contains("canonical mode"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[0].variants[0].input =
            "files/htj2k_bsets_profile0/not-in-inventory.j2k".to_owned();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("unlocked derived input must fail");
        assert!(
            error
                .to_string()
                .contains("absent from the locked inventory")
        );

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[0].variants[0]
            .component_limits
            .clear();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("missing component limits must fail");
        assert!(error.to_string().contains("component reference"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[2].variants[0].alternative_limits[1].alternative_id =
            "full-resolution-window".to_owned();
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("duplicate choice alternative limits must fail");
        assert!(error.to_string().contains("choice reference"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[1].variants[0].component_limits[0].peak_error_limit += 1;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("increasing a scalar peak limit must fail");
        assert!(error.to_string().contains("component reference"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[1].variants[0].component_limits[0]
            .mean_squared_error_limit = 0.0;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("decreasing a scalar MSE limit must fail");
        assert!(error.to_string().contains("component reference"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[2].variants[0].alternative_limits[0]
            .mean_squared_error_limit = 0.16;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("increasing an alternative MSE limit must fail");
        assert!(error.to_string().contains("choice reference"));

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets[0].cases[2].variants[0].alternative_limits[0].peak_error_limit = 16;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("decreasing an alternative peak limit must fail");
        assert!(error.to_string().contains("choice reference"));
    }

    fn derived_set_limits(
        plan: &crate::model::DecodedPixelComparisonPlan,
        set: DecodedPixelDerivedSetId,
        class: DecodedPixelComplianceClass,
        case_id: &str,
    ) -> Vec<(u8, Vec<(u64, f64)>)> {
        plan.derived_sets
            .iter()
            .find(|derived_set| derived_set.id == set && derived_set.compliance_class == class)
            .expect("derived set is recorded")
            .cases
            .iter()
            .find(|case| case.id == case_id)
            .unwrap_or_else(|| panic!("{case_id} is recorded"))
            .variants
            .iter()
            .map(|variant| {
                let limits =
                    variant
                        .component_limits
                        .iter()
                        .map(|limits| (limits.peak_error_limit, limits.mean_squared_error_limit))
                        .chain(variant.alternative_limits.iter().map(|limits| {
                            (limits.peak_error_limit, limits.mean_squared_error_limit)
                        }))
                        .collect();
                (variant.b_magb, limits)
            })
            .collect()
    }

    #[test]
    fn records_ds1_and_class1_derived_points_on_locked_inputs() {
        let (suite, plan, catalogue) = decoded_fixture();
        assert_eq!(suite.revision, 28);
        let class0 = DecodedPixelComplianceClass::Class0;
        let class1 = DecodedPixelComplianceClass::Class1;
        let ds0 = DecodedPixelDerivedSetId::Ds0;
        let ds1 = DecodedPixelDerivedSetId::Ds1;
        assert_eq!(
            plan.derived_sets
                .iter()
                .map(|derived_set| {
                    (
                        derived_set.id,
                        derived_set.compliance_class,
                        derived_set.profile,
                        derived_set.cases.len(),
                        derived_set
                            .cases
                            .iter()
                            .map(|case| case.variants.len())
                            .sum::<usize>(),
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                (ds0, class0, 0, 18, 30),
                (ds0, class1, 0, 40, 74),
                (ds1, class0, 1, 7, 10),
                (ds1, class1, 1, 17, 25),
            ]
        );

        // Spot checks of base limits plus the scaled Table C.1bis and C.4bis additions.
        let ds0_class1 = "annex-c/class1-profile0/ds0-";
        assert_eq!(
            derived_set_limits(
                &plan,
                ds0,
                class1,
                &format!("{ds0_class1}htonly/p0-06/component-0")
            ),
            vec![
                (11, vec![(3135, 86287.0)]),
                (15, vec![(635, 11287.0)]),
                (18, vec![(635, 11287.0)]),
            ]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds0,
                class1,
                &format!("{ds0_class1}htmix/p0-06/component-3")
            ),
            vec![(11, vec![(200, 2000.0)]), (18, vec![(0, 0.0)])]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds0,
                class1,
                &format!("{ds0_class1}htonly/p0-04/component-2")
            ),
            vec![(11, vec![(8, 1.17)]), (12, vec![(6, 1.07)])]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds0,
                class1,
                &format!("{ds0_class1}htonly/p0-07/component-1")
            ),
            vec![
                (11, vec![(40, 25.0)]),
                (15, vec![(2, 0.05)]),
                (16, vec![(0, 0.0)])
            ]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds0,
                class1,
                &format!("{ds0_class1}htonly/p0-15/component-0")
            ),
            vec![(11, vec![(17, 0.15)]), (14, vec![(0, 0.0)])]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds1,
                class0,
                "annex-c/class0-profile1/ds1-htonly/p1-02"
            ),
            vec![(11, vec![(37, 74.1)]), (12, vec![(35, 74.0)])]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds1,
                class0,
                "annex-c/class0-profile1/ds1-htonly/p1-04"
            ),
            vec![(9, vec![(2, 0.55), (128, 2042.0)])]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds1,
                class1,
                "annex-c/class1-profile1/ds1-htonly/p1-03/component-1"
            ),
            vec![(11, vec![(3, 0.31)]), (12, vec![(2, 0.28)])]
        );
        assert_eq!(
            derived_set_limits(
                &plan,
                ds1,
                class1,
                "annex-c/class1-profile1/ds1-htonly/p1-04/component-0"
            ),
            vec![(9, vec![(624, 3080.0)])]
        );

        // Every derived case reuses one J2K record and names locked HTJ2K inputs.
        let pack = &catalogue.packs["jpeg-2000/conformance"];
        let inventory = pack
            .manifest
            .assets
            .iter()
            .map(|asset| asset.path.as_str())
            .collect::<BTreeSet<_>>();
        for derived_set in &plan.derived_sets {
            let prefix = format!("files/htj2k_bsets_profile{}/", derived_set.profile);
            for case in &derived_set.cases {
                let reference_decoder = plan
                    .cases
                    .iter()
                    .find(|native| native.id == case.reference_case_id)
                    .map(|native| (native.decoder, native.compliance_class, native.profile))
                    .or_else(|| {
                        plan.choice_groups
                            .iter()
                            .find(|group| group.id == case.reference_case_id)
                            .map(|group| (group.decoder, group.compliance_class, group.profile))
                    });
                assert_eq!(
                    reference_decoder,
                    Some((
                        DecodedPixelDecoder::J2k,
                        derived_set.compliance_class,
                        derived_set.profile
                    )),
                    "{} reference",
                    case.id
                );
                for variant in &case.variants {
                    assert!(
                        inventory.contains(variant.input.as_str()),
                        "{}",
                        variant.input
                    );
                    assert!(variant.input.starts_with(&prefix), "{}", variant.input);
                    assert!(inspection_format_matches(
                        &suite,
                        &plan.pack_id,
                        &variant.input,
                        InspectionFormat::Htj2k
                    ));
                }
            }
        }

        // Class 1HFh needs M_MAGB >= 20 and the HTJ2K codestream's CAP signals B_MAGB 14.
        let bounds = plan
            .cases
            .iter()
            .map(|case| {
                (
                    case.id.as_str(),
                    case.decoder,
                    case.b_magb,
                    case.minimum_m_magb,
                )
            })
            .filter(|(_, decoder, b_magb, minimum)| {
                *decoder == DecodedPixelDecoder::Htj2k || b_magb.is_some() || minimum.is_some()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            bounds,
            (0..3)
                .map(|component| {
                    (
                        [
                            "annex-c/class1hf-profile1/hifi-ht1-02/component-0",
                            "annex-c/class1hf-profile1/hifi-ht1-02/component-1",
                            "annex-c/class1hf-profile1/hifi-ht1-02/component-2",
                        ][component],
                        DecodedPixelDecoder::Htj2k,
                        Some(14),
                        Some(20),
                    )
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn rejects_invalid_generalised_derived_set_contracts() {
        let (suite, base, catalogue) = decoded_fixture();
        let set_index = |comparison: &crate::model::DecodedPixelComparisonPlan,
                         set: DecodedPixelDerivedSetId,
                         class: DecodedPixelComplianceClass| {
            comparison
                .derived_sets
                .iter()
                .position(|derived_set| {
                    derived_set.id == set && derived_set.compliance_class == class
                })
                .expect("derived set is recorded")
        };
        let reject_with = |suite: &SuiteManifest,
                           update: &dyn Fn(&mut crate::model::DecodedPixelComparisonPlan),
                           expected: &str| {
            let mut comparison = base.clone();
            update(&mut comparison);
            let error =
                validate_decoded_pixel_comparison_plan(suite, &comparison, &catalogue.packs)
                    .expect_err("invalid derived-set contract must fail");
            assert!(
                error.to_string().contains(expected),
                "{error} does not contain {expected}"
            );
        };
        let reject = |update: &dyn Fn(&mut crate::model::DecodedPixelComparisonPlan),
                      expected: &str| reject_with(&suite, update, expected);
        let ds0 = DecodedPixelDerivedSetId::Ds0;
        let ds1 = DecodedPixelDerivedSetId::Ds1;
        let class0 = DecodedPixelComplianceClass::Class0;
        let class1 = DecodedPixelComplianceClass::Class1;
        let unsupported = "unsupported derived-set identity";

        reject(
            &|comparison| {
                let index = set_index(comparison, ds1, class0);
                comparison.derived_sets[index].profile = 0;
            },
            unsupported,
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds1, class1);
                comparison.derived_sets[index].compliance_class =
                    DecodedPixelComplianceClass::Class1Hf;
            },
            unsupported,
        );
        reject(
            &|comparison| {
                let duplicate = comparison.derived_sets[set_index(comparison, ds1, class0)].clone();
                comparison.derived_sets.push(duplicate);
            },
            "repeats decoded-pixel derived set DS1",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds0, class1);
                comparison.derived_sets.remove(index);
            },
            "DS1 class1-profile1 contract lacks the DS0 contract at the same class",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds0, class1);
                comparison.derived_sets[index]
                    .cases
                    .retain(|case| !case.id.ends_with("/p0-13/component-3"));
            },
            "exact canonical HTONLY and HTMIX case points",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds1, class1);
                let case = comparison.derived_sets[index]
                    .cases
                    .iter_mut()
                    .find(|case| case.id.ends_with("/p1-05/component-1"))
                    .expect("P1.05 component 1 exists");
                case.reference_case_id = "annex-c/class1-profile1/p1-05/component-2".to_owned();
            },
            "inconsistent identity",
        );
        // Removing the J2K record the derived case reuses breaks the exact reference cover.
        reject(
            &|comparison| {
                comparison
                    .cases
                    .retain(|case| case.id != "annex-c/class1-profile1/p1-07/component-1");
            },
            "references do not cover exactly the J2K records",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds1, class1);
                comparison.derived_sets[index].cases[0].variants[0].input =
                    "files/htj2k_bsets_profile0/p0_01_bset/ds0_ht_01_b11.j2k".to_owned();
            },
            "canonical mode",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds0, class1);
                let case = comparison.derived_sets[index]
                    .cases
                    .iter_mut()
                    .find(|case| case.id.ends_with("htonly/p0-06/component-0"))
                    .expect("P0.06 component 0 exists");
                case.variants[0].component_limits[0].peak_error_limit -= 1;
            },
            "component reference",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds1, class1);
                let case = comparison.derived_sets[index]
                    .cases
                    .iter_mut()
                    .find(|case| case.id.ends_with("p1-02/component-2"))
                    .expect("P1.02 component 2 exists");
                case.variants[0].component_limits[0].mean_squared_error_limit = 1.1510000001;
            },
            "component reference",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds1, class1);
                let case = comparison.derived_sets[index]
                    .cases
                    .iter_mut()
                    .find(|case| case.id.ends_with("p1-02/component-2"))
                    .expect("P1.02 component 2 exists");
                case.variants[0].component_limits[0].component = 0;
            },
            "component reference",
        );
        reject(
            &|comparison| {
                let index = set_index(comparison, ds1, class0);
                let case = comparison.derived_sets[index]
                    .cases
                    .iter_mut()
                    .find(|case| case.id.ends_with("p1-04"))
                    .expect("P1.04 exists");
                case.variants[0].alternative_limits[1].peak_error_limit = 129;
            },
            "choice reference",
        );
        // A BSET input must never also serve a native record.
        reject(
            &|comparison| {
                let case = comparison
                    .cases
                    .iter_mut()
                    .find(|case| case.id == "annex-c/class1hf-profile1/hifi-ht1-02/component-0")
                    .expect("HTJ2K Class 1HF record exists");
                case.input = "files/htj2k_bsets_profile1/p1_01_bset/ds1_ht_01_b11.j2k".to_owned();
            },
            "repeats decoded-pixel input files/htj2k_bsets_profile1/p1_01_bset/ds1_ht_01_b11.j2k",
        );

        let mut reclassified = suite.clone();
        reclassified
            .inspection
            .as_mut()
            .expect("suite has an inspection plan")
            .classifications
            .iter_mut()
            .find(|classification| {
                classification.path_prefix.as_deref() == Some("files/htj2k_bsets_profile1/")
            })
            .expect("Profile-1 BSETs are classified")
            .format = InspectionFormat::J2k;
        reject_with(&reclassified, &|_| {}, "is not classified as HTJ2K");
    }

    #[test]
    fn requires_htj2k_magnitude_bounds_only_on_htj2k_records() {
        let (suite, base, catalogue) = decoded_fixture();
        let reject = |id: &str, update: &dyn Fn(&mut crate::model::DecodedPixelComparisonCase)| {
            let mut comparison = base.clone();
            update(
                comparison
                    .cases
                    .iter_mut()
                    .find(|case| case.id == id)
                    .unwrap_or_else(|| panic!("{id} is recorded")),
            );
            let error =
                validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
                    .expect_err("inconsistent magnitude bounds must fail");
            assert!(
                error
                    .to_string()
                    .contains("B_MAGB or minimum M_MAGB bounds inconsistent"),
                "{error}"
            );
        };
        let htj2k = "annex-c/class1hf-profile1/hifi-ht1-02/component-1";
        let j2k = "annex-c/class1hf-profile1/hifi-p1-02/component-1";
        reject(htj2k, &|case| case.b_magb = None);
        reject(htj2k, &|case| case.minimum_m_magb = None);
        reject(htj2k, &|case| case.minimum_m_magb = Some(19));
        reject(htj2k, &|case| case.minimum_m_magb = Some(21));
        reject(htj2k, &|case| case.b_magb = Some(7));
        reject(htj2k, &|case| case.b_magb = Some(21));
        reject(j2k, &|case| case.b_magb = Some(14));
        reject(j2k, &|case| case.minimum_m_magb = Some(20));
        reject("annex-c/class0-profile0/p0-01", &|case| {
            case.b_magb = Some(8)
        });

        let mut comparison = base.clone();
        for b_magb in [8, 20] {
            comparison
                .cases
                .iter_mut()
                .filter(|case| case.decoder == DecodedPixelDecoder::Htj2k)
                .for_each(|case| case.b_magb = Some(b_magb));
            validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
                .expect("any signalled B_MAGB within the class minimum is valid");
        }
    }

    #[test]
    fn signalled_b_magb_values_follow_part15_cap() {
        // ISO/IEC 15444-15:2019 A.3.7 maps each 5-bit P field to one B_MAGB value.
        let signalled = (0_u8..32)
            .map(|p| match p {
                0 => 8,
                1..=19 => p + 8,
                20..=30 => 4 * (p - 19) + 27,
                _ => 74,
            })
            .collect::<BTreeSet<_>>();
        for b_magb in 0..=u8::MAX {
            assert_eq!(
                is_signalled_b_magb(b_magb),
                signalled.contains(&b_magb),
                "{b_magb}"
            );
        }
    }

    #[test]
    fn bset_tables_are_ordered_and_component_consistent() {
        for rows in [DS0_BSET_ROWS, DS1_BSET_ROWS] {
            for pair in rows.windows(2) {
                assert!(
                    (pair[0].number, pair[0].coding_mode, pair[0].b_magb)
                        < (pair[1].number, pair[1].coding_mode, pair[1].b_magb),
                    "BSET rows are strictly ordered"
                );
                if (pair[0].number, pair[0].coding_mode) == (pair[1].number, pair[1].coding_mode) {
                    assert_eq!(pair[0].components.len(), pair[1].components.len());
                    assert_eq!(pair[0].reference_depth, pair[1].reference_depth);
                }
            }
            for bset_row in rows {
                assert!(matches!(bset_row.reference_depth, 4 | 8 | 12));
                assert!(!bset_row.components.is_empty());
                for addition in bset_row.components {
                    assert!(ExactDecimal::parse(addition.mean_squared_error).is_some());
                }
            }
        }
        assert!(DS1_BSET_ROWS.iter().all(|bset_row| {
            bset_row.coding_mode == DecodedPixelDerivedSetCodingMode::HtOnly
                && bset_row.reference_depth == 8
        }));
    }

    #[test]
    fn derived_limits_scale_additions_exactly() {
        // D < Dref: peak rounds up and MSE divides by 4^(Dref - D) exactly.
        assert_eq!(
            derived_limits(109, 743.0, 8, 12, add(2500, "75000")),
            Some((266, 1035.96875))
        );
        assert_eq!(
            derived_limits(10, 0.34, 8, 12, add(40, "25.0")),
            Some((13, 0.43765625))
        );
        assert_eq!(
            derived_limits(10, 0.34, 8, 12, add(2, "0.075")),
            Some((11, 0.34029296875))
        );
        // D == Dref adds unchanged; decimal addition avoids binary rounding.
        assert_eq!(
            derived_limits(5, 0.776, 8, 8, add(2, "0.1")),
            Some((7, 0.876))
        );
        assert_eq!(
            derived_limits(6, 1.051, 8, 8, add(2, "0.1")),
            Some((8, 1.151))
        );
        // D > Dref multiplies.
        assert_eq!(
            derived_limits(0, 0.0, 12, 8, add(1, "0.001")),
            Some((16, 0.256))
        );
        assert_eq!(derived_limits(u64::MAX, 0.0, 8, 8, add(1, "0")), None);
        assert_eq!(derived_limits(0, f64::NAN, 8, 8, NONE), None);
        assert_eq!(ExactDecimal::parse("1.2.3"), None);
        assert_eq!(ExactDecimal::parse(".5"), None);
        assert_eq!(ExactDecimal::parse("-1"), None);
    }

    #[test]
    fn keeps_v1_scalar_plans_compatible_but_requires_derived_normalisation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        let suite = catalogue
            .suites
            .get("layer2/conformance-jpeg-2000")
            .expect("comparison suite exists")
            .manifest
            .clone();

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.derived_sets.clear();
        comparison.output_normalisation = None;
        validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("schema-v1 scalar-only plans may omit normalisation");

        let mut comparison = suite
            .decoded_pixel_comparison
            .clone()
            .expect("comparison plan exists");
        comparison.output_normalisation = None;
        let error = validate_decoded_pixel_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect_err("derived-set plans require normalisation");
        assert!(
            error
                .to_string()
                .contains("lacks decoded-output normalisation")
        );
    }

    fn extended_fixture() -> (
        SuiteManifest,
        crate::model::ExtendedCodestreamComparisonPlan,
        Catalogue,
    ) {
        let (suite, _, catalogue) = inspection_fixture();
        let comparison = suite
            .extended_codestream_comparison
            .clone()
            .expect("extended codestream plan exists");
        (suite, comparison, catalogue)
    }

    #[test]
    fn records_the_annex_h_extended_codestreams_as_measured_only() {
        let (suite, comparison, catalogue) = extended_fixture();
        validate_extended_codestream_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("extended codestream plan validates");
        assert_eq!(comparison.standard, "ISO/IEC 15444-4:2024");
        assert_eq!(
            comparison.clauses,
            ["Annex H", "H.1", "H.2", "Table H.1"].map(String::from)
        );
        let plan = serde_json::to_value(&comparison).expect("extended plan serialises");
        assert_eq!(plan["normative_status"], "informative");
        assert_eq!(plan["stated_error_bounds"], "none");
        assert_eq!(plan["stated_reference_order"], "none");
        assert_eq!(plan["acceptance"], "measured-only");

        // Input, tool, SIZ component count and output component count of every codestream.
        let recorded = comparison
            .cases
            .iter()
            .map(|case| {
                assert_eq!((case.width, case.height), (480, 270));
                assert_eq!((case.bits_per_sample, case.signed), (8, false));
                (
                    case.id.as_str(),
                    case.input.as_str(),
                    case.coding_extension,
                    case.codestream_components,
                    case.references.len(),
                )
            })
            .collect::<Vec<_>>();
        let mct = ExtendedCodestreamCodingExtension::MultipleComponentTransformation;
        let nlt = ExtendedCodestreamCodingExtension::NonLinearTransformation;
        assert_eq!(
            recorded,
            [
                (
                    "annex-h/extended/mct1",
                    "files/codestreams_extended/mct1.j2k",
                    mct,
                    60,
                    60
                ),
                (
                    "annex-h/extended/mct2",
                    "files/codestreams_extended/mct2.j2k",
                    mct,
                    180,
                    180
                ),
                (
                    "annex-h/extended/mct3o",
                    "files/codestreams_extended/mct3o.j2k",
                    mct,
                    2,
                    3
                ),
                (
                    "annex-h/extended/nlt1",
                    "files/codestreams_extended/nlt1.j2k",
                    nlt,
                    3,
                    3
                ),
            ]
        );
    }

    /// The inferred order of the 60 `mct1` files, and of the 60 groups of three `mct2` files.
    const INFERRED_ORDER: [usize; 60] = [
        0, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 1, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 2,
        30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 3, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 4, 50,
        51, 52, 53, 54, 55, 56, 57, 58, 59, 5, 6, 7, 8, 9,
    ];

    fn numbered_references(stem: &str, numbers: impl IntoIterator<Item = usize>) -> Vec<String> {
        numbers
            .into_iter()
            .map(|number| format!("files/reference_extended/{stem}-{number}.pgx"))
            .collect()
    }

    #[test]
    fn records_inferred_reference_orders_for_mct1_and_mct2_only() {
        let (_, comparison, _) = extended_fixture();
        let triples = INFERRED_ORDER.map(|group| [3 * group, 3 * group + 1, 3 * group + 2]);
        assert_eq!(
            triples[..3],
            [[0, 1, 2], [30, 31, 32], [33, 34, 35]],
            "the second group of mct2 is the eleventh in file-number order"
        );
        let expected = [
            (
                "inferred-from-decoded-samples-by-component",
                numbered_references("mct1", INFERRED_ORDER),
            ),
            (
                "inferred-from-decoded-samples-by-component-triple",
                numbered_references("mct2", triples.into_iter().flatten()),
            ),
            ("file-number", numbered_references("mct3o", 0..3)),
            ("file-number", numbered_references("nlt1", 0..3)),
        ];
        assert_eq!(comparison.cases.len(), expected.len());
        for (case, (order, references)) in comparison.cases.iter().zip(expected) {
            let label = serde_json::to_value(case.reference_order).expect("order serialises");
            assert_eq!(label, order, "{}", case.id);
            assert_eq!(case.references, references, "{}", case.id);
        }
    }

    #[test]
    fn rejects_every_other_reference_order() {
        let (suite, comparison, catalogue) = extended_fixture();
        let assert_rejected =
            |label: &str,
             diagnostic: &str,
             plan: &crate::model::ExtendedCodestreamComparisonPlan| {
                let error =
                    validate_extended_codestream_comparison_plan(&suite, plan, &catalogue.packs)
                        .expect_err(label)
                        .to_string();
                assert!(error.contains(diagnostic), "{label}: {error}");
            };

        // The order of suite revision 26, under every label.
        for (index, stem, count) in [(0, "mct1", 60), (1, "mct2", 180)] {
            for order in [
                ExtendedCodestreamReferenceOrder::FileNumber,
                ExtendedCodestreamReferenceOrder::InferredFromDecodedSamplesByComponent,
                ExtendedCodestreamReferenceOrder::InferredFromDecodedSamplesByComponentTriple,
            ] {
                let mut changed = comparison.clone();
                let case = &mut changed.cases[index];
                let diagnostic = if case.reference_order == order {
                    "is not"
                } else {
                    "requires reference order"
                };
                case.reference_order = order;
                case.references = numbered_references(stem, 0..count);
                assert_rejected(
                    &format!("{stem} by file number, {order:?}"),
                    diagnostic,
                    &changed,
                );
            }
        }

        // The sort applied to all 180 mct2 files, not to its groups of three.
        let mut flat = (0..180).collect::<Vec<usize>>();
        flat.sort_by_key(|number| format!("{number}pgx"));
        let mut changed = comparison.clone();
        changed.cases[1].references = numbered_references("mct2", flat);
        assert_rejected("mct2 sorted file by file", "is not", &changed);

        // The validator compares every position, so any other permutation fails at one of them. Move
        // each component in turn by exchanging neighbours, then rotate and reverse the whole list.
        for index in 0..comparison.cases.len() {
            let id = &comparison.cases[index].id;
            let mut changed = comparison.clone();
            for first in 0..comparison.cases[index].references.len() - 1 {
                changed.cases[index].references.swap(first, first + 1);
                assert_rejected(&format!("{id} component {first}"), "is not", &changed);
                changed.cases[index].references.swap(first, first + 1);
            }
            changed.cases[index].references.rotate_left(1);
            assert_rejected(&format!("{id} rotated"), "is not", &changed);
            changed.cases[index].references.rotate_right(1);
            changed.cases[index].references.reverse();
            assert_rejected(&format!("{id} reversed"), "is not", &changed);
        }

        // Correct orders under another label, and an incomplete group.
        for index in 0..comparison.cases.len() {
            let mut changed = comparison.clone();
            let case = &mut changed.cases[index];
            case.reference_order = match case.reference_order {
                ExtendedCodestreamReferenceOrder::FileNumber => {
                    ExtendedCodestreamReferenceOrder::InferredFromDecodedSamplesByComponent
                }
                _ => ExtendedCodestreamReferenceOrder::FileNumber,
            };
            assert_rejected(
                &comparison.cases[index].id,
                "requires reference order",
                &changed,
            );
        }
        let mut changed = comparison.clone();
        changed.cases[1].references.pop();
        assert_rejected("mct2 incomplete group", "does not fit", &changed);
    }

    #[test]
    fn binds_every_extended_codestream_and_reference_in_the_locked_inventory_once() {
        let (_, comparison, catalogue) = extended_fixture();
        let assets = &catalogue.packs["jpeg-2000/conformance"].manifest.assets;
        let locked = |prefix: &str| {
            assets
                .iter()
                .map(|asset| asset.path.as_str())
                .filter(|path| path.starts_with(prefix))
                .collect::<BTreeSet<_>>()
        };
        let inputs = comparison
            .cases
            .iter()
            .map(|case| case.input.as_str())
            .collect::<BTreeSet<_>>();
        let references = comparison
            .cases
            .iter()
            .flat_map(|case| case.references.iter().map(String::as_str))
            .collect::<Vec<_>>();
        assert_eq!(inputs, locked("files/codestreams_extended/"));
        assert_eq!(references.len(), 60 + 180 + 3 + 3);
        assert_eq!(
            references.into_iter().collect::<BTreeSet<_>>(),
            locked("files/reference_extended/")
        );
        // Each reference holds one byte a sample after a `PG ML +8 480 270` header line.
        assert!(
            assets
                .iter()
                .filter(|asset| asset.path.starts_with("files/reference_extended/"))
                .all(|asset| asset.bytes == 17 + 480 * 270)
        );
    }

    #[test]
    fn rejects_malformed_extended_codestream_plans() {
        type Update = fn(&mut crate::model::ExtendedCodestreamComparisonPlan);
        let (suite, comparison, catalogue) = extended_fixture();
        let invalid: [(&str, &str, Update); 21] = [
            ("unselected pack", "unselected pack", |plan| {
                plan.pack_id = "common/generated-core".into()
            }),
            ("blank standard", "incomplete authority", |plan| {
                plan.standard = " ".into()
            }),
            ("no clauses", "incomplete authority", |plan| {
                plan.clauses.clear()
            }),
            ("repeated clause", "incomplete authority", |plan| {
                plan.clauses.push("H.1".into())
            }),
            ("short revision", "incomplete authority", |plan| {
                plan.retrieval_commit.truncate(7)
            }),
            ("no cases", "incomplete authority", |plan| {
                plan.cases.clear()
            }),
            ("Annex C identity", "must be named", |plan| {
                plan.cases[0].id = "annex-c/class1-profile1/mct1".into()
            }),
            ("identity of another codestream", "must be named", |plan| {
                plan.cases[0].id = "annex-h/extended/mct2".into()
            }),
            ("parent traversal", "asset", |plan| {
                plan.cases[0].input = "files/../mct1.j2k".into()
            }),
            ("absent input", "absent from the locked", |plan| {
                plan.cases[0].input = "files/codestreams_extended/mct9.j2k".into()
            }),
            ("absent reference", "absent from the locked", |plan| {
                plan.cases[0].references[0] = "files/reference_extended/mct1-60.pgx".into()
            }),
            ("input of another format", "requires a .j2k", |plan| {
                plan.cases[0].input = "files/descriptions_extended/mct1.txt".into()
            }),
            ("repeated input", "repeats", |plan| {
                plan.cases[1].input = plan.cases[0].input.clone()
            }),
            ("repeated reference", "repeats", |plan| {
                plan.cases[0].references[1] = plan.cases[0].references[0].clone()
            }),
            ("swapped components", "is not mct1-0.pgx", |plan| {
                plan.cases[0].references.swap(0, 1)
            }),
            ("reference of another codestream", "is not", |plan| {
                plan.cases.truncate(1);
                plan.cases[0].references[0] = "files/reference_extended/mct2-0.pgx".into()
            }),
            ("no references", "invalid component shape", |plan| {
                plan.cases[0].references.clear()
            }),
            ("no codestream components", "invalid component", |plan| {
                plan.cases[0].codestream_components = 0
            }),
            ("empty extent", "invalid component shape", |plan| {
                plan.cases[0].height = 0
            }),
            ("excessive depth", "invalid component shape", |plan| {
                plan.cases[0].bits_per_sample = 39
            }),
            (
                "non-linear component count",
                "without a component transformation",
                |plan| plan.cases[3].codestream_components = 2,
            ),
        ];
        for (label, diagnostic, update) in invalid {
            let mut changed = comparison.clone();
            update(&mut changed);
            let error =
                validate_extended_codestream_comparison_plan(&suite, &changed, &catalogue.packs)
                    .expect_err(label)
                    .to_string();
            assert!(error.contains(diagnostic), "{label}: {error}");
        }
    }

    #[test]
    fn keeps_extended_codestreams_out_of_annex_c_and_annex_g_plans() {
        type Update = fn(&mut SuiteManifest);
        let (suite, comparison, catalogue) = extended_fixture();
        let input = "files/codestreams_extended/nlt1.j2k";
        let reference = "files/reference_extended/nlt1-0.pgx";
        assert_eq!(comparison.cases[3].input, input);
        assert_eq!(comparison.cases[3].references[0], reference);
        let shared: [(&str, Update); 9] = [
            ("scalar input", |suite| {
                let plan = suite.decoded_pixel_comparison.as_mut().expect("plan");
                plan.cases[0].input = "files/codestreams_extended/nlt1.j2k".into();
            }),
            ("scalar reference", |suite| {
                let plan = suite.decoded_pixel_comparison.as_mut().expect("plan");
                plan.cases[0].reference = "files/reference_extended/nlt1-0.pgx".into();
            }),
            ("choice-group input", |suite| {
                let plan = suite.decoded_pixel_comparison.as_mut().expect("plan");
                plan.choice_groups[0].input = "files/codestreams_extended/nlt1.j2k".into();
            }),
            ("choice-group reference", |suite| {
                let plan = suite.decoded_pixel_comparison.as_mut().expect("plan");
                plan.choice_groups[0].alternatives[0].reference =
                    "files/reference_extended/nlt1-0.pgx".into();
            }),
            ("derived-set input", |suite| {
                let plan = suite.decoded_pixel_comparison.as_mut().expect("plan");
                plan.derived_sets[0].cases[0].variants[0].input =
                    "files/codestreams_extended/nlt1.j2k".into();
            }),
            ("rendered input", |suite| {
                let plan = suite.rendered_pixel_comparison.as_mut().expect("plan");
                plan.cases[0].input = "files/codestreams_extended/nlt1.j2k".into();
            }),
            ("rendered reference", |suite| {
                let plan = suite.rendered_pixel_comparison.as_mut().expect("plan");
                plan.cases[0].reference = "files/reference_extended/nlt1-0.pgx".into();
            }),
            ("JPH variant", |suite| {
                let plan = suite.rendered_pixel_comparison.as_mut().expect("plan");
                plan.jph_cases[0].variants[0].input = "files/codestreams_extended/nlt1.j2k".into();
            }),
            ("JPH reference", |suite| {
                let plan = suite.rendered_pixel_comparison.as_mut().expect("plan");
                plan.jph_cases[0].reference = "files/reference_extended/nlt1-0.pgx".into();
            }),
        ];
        for (label, update) in shared {
            let mut changed = suite.clone();
            update(&mut changed);
            let error = validate_extended_codestream_comparison_plan(
                &changed,
                &comparison,
                &catalogue.packs,
            )
            .expect_err(label)
            .to_string();
            assert!(error.contains("Annex C or Annex G"), "{label}: {error}");
        }

        let unclassified: [(&str, Update); 4] = [
            ("no inspection plan", |suite| suite.inspection = None),
            ("inspection of another pack", |suite| {
                suite.inspection.as_mut().expect("plan").pack_id = "common/generated-core".into();
            }),
            ("Annex C cohort", |suite| {
                let inspection = suite.inspection.as_mut().expect("plan");
                for rule in &mut inspection.classifications {
                    rule.cohort = "annex-c/class0-profile0".into();
                }
            }),
            ("HTJ2K format", |suite| {
                let inspection = suite.inspection.as_mut().expect("plan");
                for rule in &mut inspection.classifications {
                    rule.format = InspectionFormat::Htj2k;
                }
            }),
        ];
        for (label, update) in unclassified {
            let mut changed = suite.clone();
            update(&mut changed);
            let error = validate_extended_codestream_comparison_plan(
                &changed,
                &comparison,
                &catalogue.packs,
            )
            .expect_err(label)
            .to_string();
            assert!(error.contains("cohort"), "{label}: {error}");
        }

        let mut unlocked = catalogue;
        unlocked
            .packs
            .get_mut("jpeg-2000/conformance")
            .expect("pack exists")
            .manifest
            .review_state = ReviewState::Reviewed;
        assert!(
            validate_extended_codestream_comparison_plan(&suite, &comparison, &unlocked.packs)
                .is_err()
        );
    }

    #[test]
    fn extended_schema_and_model_reject_limits_classes_and_other_acceptance() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/suite.schema.json"))
                .expect("suite schema is valid JSON");
        let schema = &schema["properties"]["extended_codestream_comparison"];
        let (_, comparison, _) = extended_fixture();
        let valid = serde_json::to_value(comparison).expect("extended plan serialises");
        assert!(bounded_schema_accepts(schema, &valid));

        // Neither layer can express a limit, a compliance identity or a stronger acceptance.
        type Update = fn(&mut serde_json::Value);
        let rejected_by_both: [(&str, Update); 18] = [
            ("stated reference order", |plan| {
                plan["stated_reference_order"] = serde_json::json!("table-h1")
            }),
            ("absent order fact", |plan| {
                plan.as_object_mut()
                    .expect("plan")
                    .remove("stated_reference_order");
            }),
            ("unknown reference order", |plan| {
                plan["cases"][0]["reference_order"] = serde_json::json!("table-h1")
            }),
            ("absent reference order", |plan| {
                plan["cases"][0]
                    .as_object_mut()
                    .expect("case")
                    .remove("reference_order");
            }),
            ("plan-wide limit", |plan| {
                plan["peak_error_limit"] = serde_json::json!(1)
            }),
            ("case peak limit", |plan| {
                plan["cases"][0]["peak_error_limit"] = serde_json::json!(1)
            }),
            ("case MSE limit", |plan| {
                plan["cases"][0]["mean_squared_error_limit"] = serde_json::json!(1.0)
            }),
            ("compliance class", |plan| {
                plan["cases"][0]["compliance_class"] = serde_json::json!("1")
            }),
            ("profile", |plan| {
                plan["cases"][0]["profile"] = serde_json::json!(1)
            }),
            ("normative status", |plan| {
                plan["normative_status"] = serde_json::json!("normative")
            }),
            ("stated bounds", |plan| {
                plan["stated_error_bounds"] = serde_json::json!("table-h1")
            }),
            ("acceptance", |plan| {
                plan["acceptance"] = serde_json::json!("bounded")
            }),
            ("coding extension", |plan| {
                plan["cases"][0]["coding_extension"] = serde_json::json!("trellis")
            }),
            ("absent status", |plan| {
                plan.as_object_mut()
                    .expect("plan")
                    .remove("normative_status");
            }),
            ("absent bounds fact", |plan| {
                plan.as_object_mut()
                    .expect("plan")
                    .remove("stated_error_bounds");
            }),
            ("absent acceptance", |plan| {
                plan.as_object_mut().expect("plan").remove("acceptance");
            }),
            ("absent references", |plan| {
                plan["cases"][0]
                    .as_object_mut()
                    .expect("case")
                    .remove("references");
            }),
            ("textual signedness", |plan| {
                plan["cases"][0]["signed"] = serde_json::json!("false")
            }),
        ];
        for (label, update) in rejected_by_both {
            let changed = changed_schema_instance(&valid, update);
            assert!(!bounded_schema_accepts(schema, &changed), "schema: {label}");
            assert!(
                serde_json::from_value::<crate::model::ExtendedCodestreamComparisonPlan>(changed)
                    .is_err(),
                "model: {label}"
            );
        }

        let rejected_by_schema: [(&str, Update); 7] = [
            ("empty cases", |plan| plan["cases"] = serde_json::json!([])),
            ("empty references", |plan| {
                plan["cases"][0]["references"] = serde_json::json!([])
            }),
            ("Annex C identity", |plan| {
                plan["cases"][0]["id"] = serde_json::json!("annex-c/class1-profile1/mct1")
            }),
            ("JP2 input", |plan| {
                plan["cases"][0]["input"] = serde_json::json!("files/testfiles_jp2/file1.jp2")
            }),
            ("TIFF reference", |plan| {
                plan["cases"][0]["references"][0] = serde_json::json!("files/a.tif")
            }),
            ("excessive components", |plan| {
                plan["cases"][0]["codestream_components"] = serde_json::json!(16_385)
            }),
            ("excessive depth", |plan| {
                plan["cases"][0]["bits_per_sample"] = serde_json::json!(39)
            }),
        ];
        for (label, update) in rejected_by_schema {
            let changed = changed_schema_instance(&valid, update);
            assert!(!bounded_schema_accepts(schema, &changed), "schema: {label}");
        }
    }

    fn jpx_fixture() -> (SuiteManifest, JpxFileComparisonPlan, Catalogue) {
        let (suite, _, catalogue) = inspection_fixture();
        let comparison = suite
            .jpx_file_comparison
            .clone()
            .expect("JPX-file plan exists");
        (suite, comparison, catalogue)
    }

    #[test]
    fn records_the_annex_h_jpx_files_as_measured_only() {
        let (suite, comparison, catalogue) = jpx_fixture();
        validate_jpx_file_comparison_plan(&suite, &comparison, &catalogue.packs)
            .expect("JPX-file plan validates");
        assert_eq!(comparison.standard, "ISO/IEC 15444-4:2024");
        assert_eq!(
            comparison.clauses,
            ["Annex H", "H.1", "H.3", "Table H.2"].map(String::from)
        );
        let plan = serde_json::to_value(&comparison).expect("JPX-file plan serialises");
        assert_eq!(plan["normative_status"], "informative");
        assert_eq!(plan["stated_error_bounds"], "none");
        assert_eq!(plan["stated_picture_mapping"], "none");
        assert_eq!(plan["acceptance"], "measured-only");

        let recorded = plan["cases"]
            .as_array()
            .expect("cases")
            .iter()
            .map(|case| {
                let pictures = case["pictures"].as_array().expect("pictures").iter();
                let shapes = pictures.clone().map(|picture| {
                    serde_json::json!([
                        picture["width"],
                        picture["height"],
                        picture["components"],
                        picture["bits_per_sample"],
                        picture["signed"],
                        picture["pixel_format"],
                        picture["colour_space"],
                    ])
                });
                let references = pictures.map(|picture| match picture.get("reference") {
                    None => serde_json::Value::Null,
                    Some(reference) => serde_json::json!([
                        reference["path"],
                        reference["mapping"],
                        reference["sample_format"],
                        reference["bits_per_sample"],
                        reference["extra_channel"],
                        reference["embedded_icc_profile"],
                    ]),
                });
                serde_json::json!({
                    "id": case["id"],
                    "files": [case["input"], case["description"]],
                    "features": case["features"],
                    "shapes": shapes.collect::<Vec<_>>(),
                    "references": references.collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>();
        let by_number = "inferred-from-file-number";
        assert_eq!(
            recorded,
            [
                serde_json::json!({
                    "id": "annex-h/jpx/float",
                    "files": ["files/testfiles_jpx/float.jpx", "files/descriptions_jpx/float.txt"],
                    "features": ["non-linear-transformation", "half-float-pixel-format"],
                    "shapes": [[539, 359, 3, 16, true, "half-float", "srgb"]],
                    "references": [[
                        "files/reference_jpx/float.tif", "sole-picture", "floating-point", 32,
                        "none", false
                    ]],
                }),
                serde_json::json!({
                    "id": "annex-h/jpx/multi-img",
                    "files": [
                        "files/testfiles_jpx/multi_img.jpx", "files/descriptions_jpx/multi_img.txt"
                    ],
                    "features": ["multiple-compositing-layers"],
                    "shapes": [
                        [480, 270, 3, 8, false, "integer", "srgb"],
                        [480, 270, 3, 8, false, "integer", "srgb"]
                    ],
                    "references": [
                        [
                            "files/reference_jpx/multi_img-0.tif", by_number, "unsigned-integer", 8,
                            "constant-opaque", true
                        ],
                        [
                            "files/reference_jpx/multi_img-1.tif", by_number, "unsigned-integer", 8,
                            "constant-opaque", true
                        ]
                    ],
                }),
                serde_json::json!({
                    "id": "annex-h/jpx/reboxing",
                    "files": [
                        "files/testfiles_jpx/reboxing.jpx", "files/descriptions_jpx/reboxing.txt"
                    ],
                    "features": [
                        "multiple-compositing-layers", "fragment-table", "cross-reference"
                    ],
                    "shapes": [
                        [480, 270, 3, 8, false, "integer", "srgb"],
                        [240, 135, 1, 8, false, "integer", "greyscale"]
                    ],
                    "references": [
                        [
                            "files/reference_jpx/reboxing.tif", "inferred-from-picture-shape",
                            "unsigned-integer", 8, "none", false
                        ],
                        null
                    ],
                }),
            ]
        );

        let sources = comparison
            .discrepancies
            .iter()
            .map(|discrepancy| (discrepancy.cases.len(), discrepancy.source.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            sources,
            [
                (3, "ISO/IEC 15444-4:2024 H.3"),
                (1, "ISO/IEC 15444-4:2024 Table H.2"),
                (1, "files/descriptions_jpx/reboxing.txt"),
                (3, "ISO/IEC 15444-2:2021 M.8"),
                (1, "ISO/IEC 15444-2:2021 M.9.2.5"),
                (1, "ISO/IEC 15444-2:2021 M.9.2.7"),
                (1, "ISO/IEC 15444-2:2021 M.11.1"),
                (1, "ISO/IEC 15444-2:2021 M.11.1 and Table M.14"),
                (1, "ISO/IEC 15444-2:2021 M.11.4"),
            ]
        );
    }

    #[test]
    fn binds_every_jpx_file_description_and_reference_of_the_pack() {
        let (_, comparison, catalogue) = jpx_fixture();
        let bound = comparison
            .cases
            .iter()
            .flat_map(|case| {
                let references = case
                    .pictures
                    .iter()
                    .filter_map(|item| item.reference.as_ref());
                [&case.input, &case.description]
                    .into_iter()
                    .chain(references.map(|reference| &reference.path))
            })
            .cloned()
            .collect::<BTreeSet<_>>();
        let held = catalogue.packs["jpeg-2000/conformance"]
            .manifest
            .assets
            .iter()
            .map(|asset| asset.path.clone())
            .filter(|path| {
                path.split('/')
                    .nth(1)
                    .is_some_and(|name| name.ends_with("_jpx"))
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(held.len(), 10);
        assert_eq!(bound, held);
    }

    #[test]
    fn rejects_jpx_plans_that_misstate_their_files() {
        type Update = fn(&mut JpxFileComparisonPlan);
        fn reference(plan: &mut JpxFileComparisonPlan, case: usize) -> &mut JpxPictureReference {
            plan.cases[case].pictures[0]
                .reference
                .as_mut()
                .expect("reference")
        }
        let (suite, comparison, catalogue) = jpx_fixture();
        let invalid: [(&str, &str, Update); 38] = [
            ("unselected pack", "unselected pack", |plan| {
                plan.pack_id = "common/generated-core".into()
            }),
            ("blank standard", "incomplete authority", |plan| {
                plan.standard = " ".into()
            }),
            ("no clause", "incomplete authority", |plan| {
                plan.clauses.clear()
            }),
            ("repeated clause", "incomplete authority", |plan| {
                plan.clauses[1] = plan.clauses[0].clone()
            }),
            ("short commit", "incomplete authority", |plan| {
                plan.retrieval_commit.truncate(12)
            }),
            ("no case", "incomplete authority", |plan| plan.cases.clear()),
            ("case removed", "without a case", |plan| {
                plan.discrepancies.clear();
                plan.cases.pop();
            }),
            ("repeated case", "repeats", |plan| {
                plan.cases.push(plan.cases[0].clone())
            }),
            ("Annex C identity", "must be named", |plan| {
                plan.cases[0].id = "annex-c/class1-profile1/float".into()
            }),
            ("another file's name", "must be named", |plan| {
                plan.cases[0].id = "annex-h/jpx/reboxing".into()
            }),
            ("absent input", "absent from the locked inventory", |plan| {
                plan.cases[0].input = "files/testfiles_jpx/absent.jpx".into()
            }),
            ("reference as input", "requires a .jpx input", |plan| {
                let reference = plan.cases[0].pictures[0].reference.take();
                plan.cases[0].input = reference.expect("reference").path
            }),
            ("swapped descriptions", "description is not", |plan| {
                let (first, rest) = plan.cases.split_at_mut(1);
                std::mem::swap(&mut first[0].description, &mut rest[0].description)
            }),
            ("no feature", "features do not fit", |plan| {
                plan.cases[0].features.clear()
            }),
            ("repeated feature", "features do not fit", |plan| {
                plan.cases[2].features.push(JpxFeature::FragmentTable)
            }),
            ("unmarked layers", "features do not fit", |plan| {
                plan.cases[2].features.remove(0);
            }),
            ("unmarked half floats", "features do not fit", |plan| {
                plan.cases[0].features.pop();
            }),
            (
                "half floats marked elsewhere",
                "features do not fit",
                |plan| {
                    plan.cases[1]
                        .features
                        .push(JpxFeature::HalfFloatPixelFormat)
                },
            ),
            ("no reference", "has no reference", |plan| {
                plan.cases[0].pictures[0].reference = None
            }),
            ("no picture", "features do not fit", |plan| {
                plan.cases[0].pictures.clear()
            }),
            ("empty width", "picture 0 has an invalid shape", |plan| {
                plan.cases[0].pictures[0].width = 0
            }),
            ("empty height", "picture 1 has an invalid shape", |plan| {
                plan.cases[2].pictures[1].height = 0
            }),
            (
                "three grey components",
                "picture 1 has an invalid",
                |plan| plan.cases[2].pictures[1].components = 3,
            ),
            (
                "excessive depth",
                "picture 1 has an invalid shape",
                |plan| plan.cases[2].pictures[1].bits_per_sample = 39,
            ),
            (
                "8-bit half floats",
                "picture 0 has an invalid shape",
                |plan| plan.cases[0].pictures[0].bits_per_sample = 8,
            ),
            ("signed integers", "different sample formats", |plan| {
                plan.cases[1].pictures[0].signed = true
            }),
            ("deeper reference", "different sample formats", |plan| {
                reference(plan, 1).bits_per_sample = 16
            }),
            (
                "8-bit float reference",
                "different sample formats",
                |plan| reference(plan, 0).bits_per_sample = 8,
            ),
            ("integer reference", "different sample formats", |plan| {
                reference(plan, 0).sample_format = JpxReferenceSampleFormat::UnsignedInteger
            }),
            ("exchanged references", "does not fit mapping", |plan| {
                let (first, second) = plan.cases[1].pictures.split_at_mut(1);
                std::mem::swap(&mut first[0].reference, &mut second[0].reference)
            }),
            (
                "reference of another file",
                "does not fit mapping",
                |plan| {
                    let path = reference(plan, 2).path.clone();
                    reference(plan, 1).path = path;
                    plan.cases[2].pictures[0].reference = None;
                    plan.cases.truncate(2)
                },
            ),
            ("sole of two pictures", "does not fit mapping", |plan| {
                reference(plan, 2).mapping = JpxReferenceMapping::SolePicture
            }),
            ("shape shared by two", "does not fit mapping", |plan| {
                let picture = plan.cases[2].pictures[0].clone();
                plan.cases[2].pictures[1] = JpxPicture {
                    reference: None,
                    ..picture
                }
            }),
            ("numbered sole picture", "does not fit mapping", |plan| {
                reference(plan, 0).mapping = JpxReferenceMapping::InferredFromFileNumber
            }),
            ("reference on the grey picture", "sample formats", |plan| {
                let reference = plan.cases[2].pictures[0].reference.take();
                plan.cases[2].pictures[1].reference = reference;
                plan.cases[2].pictures[1].bits_per_sample = 16
            }),
            ("discrepancy without a case", "discrepancy", |plan| {
                plan.discrepancies[0].cases.clear()
            }),
            ("discrepancy of an unknown case", "discrepancy", |plan| {
                plan.discrepancies[0].cases[0] = "annex-h/jpx/other".into()
            }),
            ("one-sided discrepancy", "discrepancy", |plan| {
                plan.discrepancies[0].found = " ".into()
            }),
        ];
        for (label, diagnostic, update) in invalid {
            let mut changed = comparison.clone();
            update(&mut changed);
            let error = validate_jpx_file_comparison_plan(&suite, &changed, &catalogue.packs)
                .expect_err(label)
                .to_string();
            assert!(error.contains(diagnostic), "{label}: {error}");
        }
    }

    #[test]
    fn keeps_jpx_files_out_of_every_other_plan() {
        type Update = fn(&mut SuiteManifest);
        let (suite, comparison, catalogue) = jpx_fixture();
        let shared: [(&str, &str, Update); 6] = [
            ("Annex C input", "another comparison plan", |suite| {
                let plan = suite.decoded_pixel_comparison.as_mut().expect("plan");
                plan.cases[0].input = "files/testfiles_jpx/float.jpx".into();
            }),
            ("Annex G reference", "another comparison plan", |suite| {
                let plan = suite.rendered_pixel_comparison.as_mut().expect("plan");
                plan.cases[0].reference = "files/reference_jpx/float.tif".into();
            }),
            ("extended input", "another comparison plan", |suite| {
                let plan = suite.extended_codestream_comparison.as_mut().expect("plan");
                plan.cases[0].input = "files/testfiles_jpx/reboxing.jpx".into();
            }),
            ("extended reference", "another comparison plan", |suite| {
                let plan = suite.extended_codestream_comparison.as_mut().expect("plan");
                plan.cases[0].references[0] = "files/reference_jpx/multi_img-1.tif".into();
            }),
            ("Annex C cohort", "inspected outside", |suite| {
                let rule = &mut suite.inspection.as_mut().expect("plan").classifications[0];
                rule.path = Some("files/testfiles_jpx/float.jpx".into());
                rule.path_prefix = None;
                rule.cohort = "annex-c/class1-profile1".into();
            }),
            ("Annex G cohort", "inspected outside", |suite| {
                let rule = &mut suite.inspection.as_mut().expect("plan").classifications[0];
                rule.path_prefix = Some("files/testfiles_jpx/".into());
                rule.path = None;
                rule.cohort = "annex-g/jp2".into();
            }),
        ];
        for (label, diagnostic, update) in shared {
            let mut changed = suite.clone();
            update(&mut changed);
            let error = validate_jpx_file_comparison_plan(&changed, &comparison, &catalogue.packs)
                .expect_err(label)
                .to_string();
            assert!(error.contains(diagnostic), "{label}: {error}");
        }

        // The other plans refuse a JPX input themselves, so moving a file there also fails.
        let mut extended = suite
            .extended_codestream_comparison
            .clone()
            .expect("extended plan exists");
        extended.cases[0].input = "files/testfiles_jpx/float.jpx".into();
        assert!(
            validate_extended_codestream_comparison_plan(&suite, &extended, &catalogue.packs)
                .is_err()
        );

        let mut unlocked = catalogue;
        unlocked
            .packs
            .get_mut("jpeg-2000/conformance")
            .expect("pack exists")
            .manifest
            .review_state = ReviewState::Reviewed;
        assert!(validate_jpx_file_comparison_plan(&suite, &comparison, &unlocked.packs).is_err());
    }

    #[test]
    fn catalogue_check_reads_the_jpx_plan() {
        let (_, _, mut catalogue) = jpx_fixture();
        let suite = catalogue
            .suites
            .get_mut("layer2/conformance-jpeg-2000")
            .expect("suite exists");
        let plan = suite.manifest.jpx_file_comparison.as_mut().expect("plan");
        plan.cases[0].id = "annex-h/jpx/other".into();
        let error = catalogue.check().expect_err("misnamed case").to_string();
        assert!(error.contains("must be named"), "{error}");
    }

    #[test]
    fn jpx_schema_and_model_reject_limits_classes_and_other_acceptance() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/suite.schema.json"))
                .expect("suite schema is valid JSON");
        let schema = &schema["properties"]["jpx_file_comparison"];
        let (_, comparison, _) = jpx_fixture();
        let valid = serde_json::to_value(comparison).expect("JPX-file plan serialises");
        assert!(bounded_schema_accepts(schema, &valid));

        type Update = fn(&mut serde_json::Value);
        fn set(value: &mut serde_json::Value, path: &str, key: &str, new: serde_json::Value) {
            let object = value.pointer_mut(path).expect("path exists");
            object
                .as_object_mut()
                .expect("object")
                .insert(key.into(), new);
        }
        const CASE: &str = "/cases/0";
        const PICTURE: &str = "/cases/0/pictures/0";
        const REFERENCE: &str = "/cases/0/pictures/0/reference";
        let rejected_by_both: [(&str, Update); 17] = [
            ("plan limit", |plan| {
                set(plan, "", "peak_error_limit", 1.into())
            }),
            ("case limit", |plan| {
                set(plan, CASE, "peak_error_limit", 1.into())
            }),
            ("picture limit", |plan| {
                set(plan, PICTURE, "mean_squared_error_limit", 1.into())
            }),
            ("reference limit", |plan| {
                set(plan, REFERENCE, "peak_error_limit", 1.into())
            }),
            ("compliance class", |plan| {
                set(plan, CASE, "compliance_class", "1".into())
            }),
            ("profile", |plan| set(plan, CASE, "profile", 1.into())),
            ("normative status", |plan| {
                set(plan, "", "normative_status", "normative".into())
            }),
            ("stated bounds", |plan| {
                set(plan, "", "stated_error_bounds", "table-h2".into())
            }),
            ("stated mapping", |plan| {
                set(plan, "", "stated_picture_mapping", "table-h2".into())
            }),
            ("acceptance", |plan| {
                set(plan, "", "acceptance", "bounded".into())
            }),
            ("unknown feature", |plan| {
                plan["cases"][0]["features"][0] = "animation".into()
            }),
            ("unknown mapping", |plan| {
                set(plan, REFERENCE, "mapping", "stated".into())
            }),
            ("unknown pixel format", |plan| {
                set(plan, PICTURE, "pixel_format", "mantissa".into())
            }),
            ("unknown colour space", |plan| {
                set(plan, PICTURE, "colour_space", "sycc".into())
            }),
            ("unknown sample format", |plan| {
                set(plan, REFERENCE, "sample_format", "signed-integer".into())
            }),
            ("unknown extra channel", |plan| {
                set(plan, REFERENCE, "extra_channel", "opacity".into())
            }),
            ("one-sided discrepancy", |plan| {
                let discrepancy = plan["discrepancies"][0].as_object_mut();
                discrepancy.expect("discrepancy").remove("found");
            }),
        ];
        for (label, update) in rejected_by_both {
            let changed = changed_schema_instance(&valid, update);
            assert!(!bounded_schema_accepts(schema, &changed), "schema: {label}");
            assert!(
                serde_json::from_value::<JpxFileComparisonPlan>(changed).is_err(),
                "model: {label}"
            );
        }

        // Only the reference of a picture is optional.
        for (path, optional) in [
            ("", None),
            (CASE, None),
            (PICTURE, Some("reference")),
            (REFERENCE, None),
            ("/discrepancies/0", None),
        ] {
            let object = valid.pointer(path).and_then(serde_json::Value::as_object);
            for key in object.expect("object").keys() {
                let mut changed = valid.clone();
                let target = changed.pointer_mut(path).expect("path exists");
                target.as_object_mut().expect("object").remove(key);
                let expected = optional == Some(key.as_str());
                let label = format!("{path}/{key}");
                assert_eq!(
                    bounded_schema_accepts(schema, &changed),
                    expected,
                    "{label}"
                );
                assert_eq!(
                    serde_json::from_value::<JpxFileComparisonPlan>(changed).is_ok(),
                    expected,
                    "{label}"
                );
            }
        }

        let rejected_by_schema: [(&str, Update); 10] = [
            ("empty cases", |plan| {
                set(plan, "", "cases", serde_json::json!([]))
            }),
            ("empty pictures", |plan| {
                set(plan, CASE, "pictures", serde_json::json!([]))
            }),
            ("empty features", |plan| {
                set(plan, CASE, "features", serde_json::json!([]))
            }),
            ("repeated feature", |plan| {
                let features = plan["cases"][0]["features"].as_array_mut();
                let features = features.expect("features");
                features.push(features[0].clone());
            }),
            ("Annex C identity", |plan| {
                set(plan, CASE, "id", "annex-c/class1-profile1/float".into())
            }),
            ("JP2 input", |plan| {
                set(plan, CASE, "input", "files/testfiles_jp2/file1.jp2".into())
            }),
            ("TIFF description", |plan| {
                set(
                    plan,
                    CASE,
                    "description",
                    "files/reference_jpx/float.tif".into(),
                )
            }),
            ("PGX reference", |plan| {
                set(plan, REFERENCE, "path", "files/a.pgx".into())
            }),
            ("reference depth", |plan| {
                set(plan, REFERENCE, "bits_per_sample", 12.into())
            }),
            ("excessive depth", |plan| {
                set(plan, PICTURE, "bits_per_sample", 39.into())
            }),
        ];
        for (label, update) in rejected_by_schema {
            let changed = changed_schema_instance(&valid, update);
            assert!(!bounded_schema_accepts(schema, &changed), "schema: {label}");
        }
    }

    #[test]
    fn repository_catalogue_is_internally_consistent() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalogue = Catalogue::open(root).expect("repository catalogue opens");
        assert_eq!(catalogue.cache_environment(), "EMUELLA_TESTDATA_CACHE");
        let report = catalogue.check().expect("repository catalogue checks");
        assert!(report.pack_count >= 9);
        assert!(report.suite_count >= 7);
        assert!(report.asset_count >= 18);
        let verification = catalogue
            .verify("common/generated-core", None)
            .expect("generated core verifies");
        assert_eq!(verification.checked_assets, 18);
    }
}
