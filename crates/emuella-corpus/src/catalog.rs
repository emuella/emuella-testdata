use crate::model::{
    AssetInventoryManifest, AssetRecord, CatalogueManifest, DecodedPixelComplianceClass,
    DecodedPixelDecoder, DecodedPixelDerivedSetCodingMode, DecodedPixelDerivedSetId,
    DecodedPixelDerivedSetSelection, DecodedPixelNormalisationStep, InspectionExpectation,
    InspectionFormat, PackKind, PackManifest, RenderedColourSpace, RenderedReferenceLayout,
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

struct ExpectedDs0Case {
    reference_number: &'static str,
    coding_mode: DecodedPixelDerivedSetCodingMode,
    variants: &'static [ExpectedDs0Variant],
}

struct ExpectedDs0Variant {
    b_magb: u8,
    peak_error_limit: u64,
    mean_squared_error_limit: f64,
}

// Fail-closed transcription of the Class-0 Profile-0 DS0 BSET matrix and final
// inclusive limits from ISO/IEC 15444-4:2024, Tables C.1 and C.1bis (PDF pages
// 31 and 32). Limits include the bit-depth-scaled Part 4 additions.
const DS0_EXPECTED_CASES: &[ExpectedDs0Case] = &[
    ExpectedDs0Case {
        reference_number: "01",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 11,
            peak_error_limit: 0,
            mean_squared_error_limit: 0.0,
        }],
    },
    ExpectedDs0Case {
        reference_number: "02",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 1,
                mean_squared_error_limit: 0.001,
            },
            ExpectedDs0Variant {
                b_magb: 12,
                peak_error_limit: 0,
                mean_squared_error_limit: 0.0,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "03",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 17,
                mean_squared_error_limit: 0.15,
            },
            ExpectedDs0Variant {
                b_magb: 14,
                peak_error_limit: 0,
                mean_squared_error_limit: 0.0,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "04",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 35,
                mean_squared_error_limit: 55.9,
            },
            ExpectedDs0Variant {
                b_magb: 12,
                peak_error_limit: 33,
                mean_squared_error_limit: 55.8,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "05",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 54,
                mean_squared_error_limit: 68.0,
            },
            ExpectedDs0Variant {
                b_magb: 12,
                peak_error_limit: 54,
                mean_squared_error_limit: 68.0,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "06",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 266,
                mean_squared_error_limit: 1035.96875,
            },
            ExpectedDs0Variant {
                b_magb: 15,
                peak_error_limit: 109,
                mean_squared_error_limit: 743.0,
            },
            ExpectedDs0Variant {
                b_magb: 18,
                peak_error_limit: 109,
                mean_squared_error_limit: 743.0,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "06",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtMix,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 109,
                mean_squared_error_limit: 743.0,
            },
            ExpectedDs0Variant {
                b_magb: 18,
                peak_error_limit: 109,
                mean_squared_error_limit: 743.0,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "07",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 13,
                mean_squared_error_limit: 0.43765625,
            },
            ExpectedDs0Variant {
                b_magb: 15,
                peak_error_limit: 11,
                mean_squared_error_limit: 0.34029296875,
            },
            ExpectedDs0Variant {
                b_magb: 16,
                peak_error_limit: 10,
                mean_squared_error_limit: 0.34,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "08",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 10,
                mean_squared_error_limit: 6.89578125,
            },
            ExpectedDs0Variant {
                b_magb: 15,
                peak_error_limit: 7,
                mean_squared_error_limit: 6.72,
            },
            ExpectedDs0Variant {
                b_magb: 16,
                peak_error_limit: 7,
                mean_squared_error_limit: 6.72,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "09",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 11,
            peak_error_limit: 4,
            mean_squared_error_limit: 1.47,
        }],
    },
    ExpectedDs0Case {
        reference_number: "10",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 11,
            peak_error_limit: 10,
            mean_squared_error_limit: 2.84,
        }],
    },
    ExpectedDs0Case {
        reference_number: "11",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 10,
            peak_error_limit: 0,
            mean_squared_error_limit: 0.0,
        }],
    },
    ExpectedDs0Case {
        reference_number: "12",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 11,
            peak_error_limit: 0,
            mean_squared_error_limit: 0.0,
        }],
    },
    ExpectedDs0Case {
        reference_number: "13",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 11,
            peak_error_limit: 0,
            mean_squared_error_limit: 0.0,
        }],
    },
    ExpectedDs0Case {
        reference_number: "14",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 11,
            peak_error_limit: 0,
            mean_squared_error_limit: 0.0,
        }],
    },
    ExpectedDs0Case {
        reference_number: "15",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[
            ExpectedDs0Variant {
                b_magb: 11,
                peak_error_limit: 17,
                mean_squared_error_limit: 0.15,
            },
            ExpectedDs0Variant {
                b_magb: 14,
                peak_error_limit: 0,
                mean_squared_error_limit: 0.0,
            },
        ],
    },
    ExpectedDs0Case {
        reference_number: "15",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtMix,
        variants: &[ExpectedDs0Variant {
            b_magb: 8,
            peak_error_limit: 0,
            mean_squared_error_limit: 0.0,
        }],
    },
    ExpectedDs0Case {
        reference_number: "16",
        coding_mode: DecodedPixelDerivedSetCodingMode::HtOnly,
        variants: &[ExpectedDs0Variant {
            b_magb: 11,
            peak_error_limit: 0,
            mean_squared_error_limit: 0.0,
        }],
    },
];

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
        .filter(|classification| {
            classification.path.as_deref() == Some(input)
                || classification
                    .path_prefix
                    .as_deref()
                    .is_some_and(|prefix| input.starts_with(prefix))
        })
        .map(|classification| classification.format)
        .eq([expected])
}

fn has_ascii_graphic(value: &str) -> bool {
    value.bytes().any(|byte| (b'!'..=b'~').contains(&byte))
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
    // Table C.8 binds one Class 1HF reference set to a J2K and an HTJ2K codestream, so a
    // reference is unique per decoder rather than across the plan.
    let mut reference_paths = BTreeSet::new();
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
        if !reference_paths.insert((case.decoder, case.reference.as_str())) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats decoded-pixel reference {} for one decoder",
                suite.id, case.reference
            )));
        }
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
            if !reference_paths.insert((group.decoder, alternative.reference.as_str())) {
                return Err(CatalogueError::message(format!(
                    "suite {} repeats decoded-pixel reference {} for one decoder",
                    suite.id, alternative.reference
                )));
            }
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
    let mut derived_set_ids = BTreeSet::new();
    let mut derived_case_keys = BTreeSet::new();
    for derived_set in &comparison.derived_sets {
        if !derived_set_ids.insert(derived_set.id) {
            return Err(CatalogueError::message(format!(
                "suite {} repeats decoded-pixel derived set {:?}",
                suite.id, derived_set.id
            )));
        }
        if derived_set.id != DecodedPixelDerivedSetId::Ds0
            || derived_set.profile != 0
            || derived_set.compliance_class != 0
            || derived_set.selection
                != DecodedPixelDerivedSetSelection::GreatestBMagbNotExceedingMMagb
            || derived_set.cases.is_empty()
        {
            return Err(CatalogueError::message(format!(
                "suite {} has an unsupported derived-set identity, profile, class, or selection rule",
                suite.id
            )));
        }
        let expected_case_ids = DS0_EXPECTED_CASES
            .iter()
            .map(|case| {
                let mode = match case.coding_mode {
                    DecodedPixelDerivedSetCodingMode::HtOnly => "htonly",
                    DecodedPixelDerivedSetCodingMode::HtMix => "htmix",
                };
                format!(
                    "annex-c/class0-profile0/ds0-{mode}/p0-{}",
                    case.reference_number
                )
            })
            .collect::<BTreeSet<_>>();
        let actual_case_ids = derived_set
            .cases
            .iter()
            .map(|case| case.id.as_str())
            .collect::<BTreeSet<_>>();
        if actual_case_ids
            != expected_case_ids
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>()
        {
            return Err(CatalogueError::message(format!(
                "suite {} DS0 Class-0 Profile-0 contract does not contain the exact 18 HTONLY and HTMIX case points",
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
            let reference_number = derived_case
                .reference_case_id
                .strip_prefix("annex-c/class0-profile0/p0-")
                .filter(|number| {
                    number.len() == 2 && number.bytes().all(|byte| byte.is_ascii_digit())
                })
                .ok_or_else(|| {
                    CatalogueError::message(format!(
                        "suite {} derived-set case {} does not reference a Class-0 Profile-0 case",
                        suite.id, derived_case.id
                    ))
                })?;
            let expected_case_id = match derived_case.coding_mode {
                DecodedPixelDerivedSetCodingMode::HtOnly => {
                    format!("annex-c/class0-profile0/ds0-htonly/p0-{reference_number}")
                }
                DecodedPixelDerivedSetCodingMode::HtMix => {
                    format!("annex-c/class0-profile0/ds0-htmix/p0-{reference_number}")
                }
            };
            if derived_case.id != expected_case_id || derived_case.variants.is_empty() {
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
            let expected_case = DS0_EXPECTED_CASES
                .iter()
                .find(|expected| {
                    expected.reference_number == reference_number
                        && expected.coding_mode == derived_case.coding_mode
                })
                .ok_or_else(|| {
                    CatalogueError::message(format!(
                        "suite {} derived-set case {} is absent from the canonical DS0 matrix",
                        suite.id, derived_case.id
                    ))
                })?;
            if derived_case.variants.len() != expected_case.variants.len() {
                return Err(CatalogueError::message(format!(
                    "suite {} derived-set case {} does not contain the canonical DS0 variant matrix",
                    suite.id, derived_case.id
                )));
            }
            let mut previous_b_magb = None;
            for (variant, expected_variant) in derived_case
                .variants
                .iter()
                .zip(expected_case.variants.iter())
            {
                validate_relative_path("decoded-pixel derived-set input", &variant.input)?;
                if previous_b_magb.is_some_and(|previous| previous >= variant.b_magb) {
                    return Err(CatalogueError::message(format!(
                        "suite {} derived-set case {} variants are not strictly ordered by B_MAGB",
                        suite.id, derived_case.id
                    )));
                }
                previous_b_magb = Some(variant.b_magb);
                if !inputs.paths.insert(variant.input.as_str()) {
                    return Err(CatalogueError::message(format!(
                        "suite {} repeats decoded-pixel input {}",
                        suite.id, variant.input
                    )));
                }
                let input = inventory.get(variant.input.as_str()).ok_or_else(|| {
                    CatalogueError::message(format!(
                        "suite {} derived-set case {} input is absent from the locked inventory",
                        suite.id, derived_case.id
                    ))
                })?;
                let mode_prefix = match derived_case.coding_mode {
                    DecodedPixelDerivedSetCodingMode::HtOnly => "ht",
                    DecodedPixelDerivedSetCodingMode::HtMix => "hm",
                };
                let expected_input = format!(
                    "files/htj2k_bsets_profile0/p0_{reference_number}_bset/ds0_{mode_prefix}_{reference_number}_b{}.j2k",
                    expected_variant.b_magb
                );
                if variant.b_magb != expected_variant.b_magb || input.path != expected_input {
                    return Err(CatalogueError::message(format!(
                        "suite {} derived-set case {} input does not match the canonical mode, profile, case, or B_MAGB variant",
                        suite.id, derived_case.id
                    )));
                }
                if scalar_reference.is_some_and(|reference| {
                    !variant.alternative_limits.is_empty()
                        || variant.component_limits.len() != 1
                        || variant.component_limits[0].component != reference.component
                        || variant.component_limits[0].peak_error_limit < reference.peak_error_limit
                        || variant.component_limits[0].mean_squared_error_limit
                            < reference.mean_squared_error_limit
                        || variant.component_limits[0].peak_error_limit
                            != expected_variant.peak_error_limit
                        || variant.component_limits[0]
                            .mean_squared_error_limit
                            .to_bits()
                            != expected_variant.mean_squared_error_limit.to_bits()
                        || !valid_derived_limits(
                            variant.component_limits[0].mean_squared_error_limit,
                        )
                }) {
                    return Err(CatalogueError::message(format!(
                        "suite {} derived-set case {} has limits inconsistent with its component reference",
                        suite.id, derived_case.id
                    )));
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
                            limits.peak_error_limit < alternative.peak_error_limit
                                || limits.mean_squared_error_limit
                                    < alternative.mean_squared_error_limit
                                || limits.peak_error_limit != expected_variant.peak_error_limit
                                || limits.mean_squared_error_limit.to_bits()
                                    != expected_variant.mean_squared_error_limit.to_bits()
                                || !valid_derived_limits(limits.mean_squared_error_limit)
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
            .filter(|(_, classification)| {
                classification
                    .path
                    .as_deref()
                    .is_some_and(|path| path == asset.path)
                    || classification
                        .path_prefix
                        .as_deref()
                        .is_some_and(|prefix| asset.path.starts_with(prefix))
            })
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
                        "object" | "array" | "string" | "integer" | "number"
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
            assert_eq!(
                items.get("type").and_then(serde_json::Value::as_str),
                Some("string"),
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
        assert_eq!(suite.revision, 24);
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
        let numeric_unique_schema = serde_json::json!({
            "type": "array",
            "uniqueItems": true,
            "items": { "type": "number" }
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
        assert_eq!(decoded.derived_sets.len(), 1);
        assert_eq!(decoded.derived_sets[0].cases.len(), 18);
        validate_decoded_pixel_comparison_plan(&suite, decoded, &catalogue.packs)
            .expect("native and DS0 contracts remain valid");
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
            "repeats decoded-pixel reference files/reference_class1HF_profile1/hifi_02-0.pgx for one decoder",
        );
        reject(
            &|comparison| {
                let index = case(comparison, "annex-c/class1-profile1/p1-02/component-1");
                comparison.cases[index].reference =
                    "files/reference_class1_profile1/c1p1_02-0.pgx".to_owned();
            },
            "for one decoder",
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
        assert_eq!(plan.derived_sets.len(), 1);
        let derived_set = &plan.derived_sets[0];
        assert_eq!(derived_set.id, DecodedPixelDerivedSetId::Ds0);
        assert_eq!(derived_set.profile, 0);
        assert_eq!(derived_set.compliance_class, 0);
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
