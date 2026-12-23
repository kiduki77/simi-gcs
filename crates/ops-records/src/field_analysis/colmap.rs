//! The pinned COLMAP: its pin file, the install check, the `project.ini` each step reads, and the
//! product's [`SfmRunner`] over `cli-sandbox`.
//!
//! Each step is `<colmap.exe> <subcommand> --project_path <work>/project.ini`, and the analyser
//! writes the ini for that subcommand right before it starts: COLMAP refuses an option another
//! subcommand owns. Image names are `<device>/<sortie>/<generation>/<path>`; `image_list.txt`
//! names the same photos by their archive paths (`<device>/<sortie>/g<generation>/<path>`) under
//! `image_path`, the archive root.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use capture_quality::{SparseModel, read_sparse};
use cli_sandbox::{AllowedCommand, Allowlist, Arg, Executable, Exit, Sandboxed};
use sha2::{Digest, Sha256};
use simi_http::BoxFuture;
use simi_store::rusqlite::{Connection, OpenFlags, params};

use super::{
    COLMAP_VERSION, ColmapBuild, ColmapCheck, ColmapInstall, ColmapPin, SfmChild, SfmReadError,
    SfmRunner, SfmStartError, SfmStep, SfmSubcommand, StepExit,
};
use crate::field_analysis::AnalysisNote;

pub(crate) const PROJECT_INI: &str = "project.ini";
pub(crate) const IMAGE_LIST: &str = "image_list.txt";
const DATABASE: &str = "database.db";
const SPARSE: &str = "sparse";

impl ColmapPin {
    /// `deploy/windows/colmap.version`: `version`, `cuda` and `cpu` lines, `#` comments.
    pub fn parse(text: &str) -> Option<ColmapPin> {
        let (mut version, mut cuda, mut cpu) = (None, None, None);
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once(' ')?;
            let value = value.trim();
            let slot = match key {
                "version" => &mut version,
                "cuda" => &mut cuda,
                "cpu" => &mut cpu,
                _ => return None,
            };
            if slot.replace(value.to_owned()).is_some() {
                return None;
            }
        }
        let sha = |hex: Option<String>| {
            hex.filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|hex| hex.to_ascii_lowercase())
        };
        Some(ColmapPin {
            version: version?,
            cuda_sha256: sha(cuda)?,
            cpu_sha256: sha(cpu)?,
        })
    }
}

impl ColmapInstall {
    /// The builds under `<install>/tools/colmap/{cuda,cpu}/bin/colmap.exe`.
    pub fn under(install: &Path, pin: ColmapPin) -> ColmapInstall {
        let exe = |build: &str| {
            install
                .join("tools/colmap")
                .join(build)
                .join("bin")
                .join("colmap.exe")
        };
        ColmapInstall {
            cuda_executable: exe("cuda"),
            cpu_executable: exe("cpu"),
            pin,
        }
    }

    pub(crate) fn executable(&self, build: ColmapBuild) -> &Path {
        match build {
            ColmapBuild::Cuda => &self.cuda_executable,
            ColmapBuild::Cpu => &self.cpu_executable,
        }
    }

    fn pinned_sha256(&self, build: ColmapBuild) -> &str {
        match build {
            ColmapBuild::Cuda => &self.pin.cuda_sha256,
            ColmapBuild::Cpu => &self.pin.cpu_sha256,
        }
    }
}

/// Why a build may not run, as the note the analysis keeps.
fn problem(install: &ColmapInstall, build: ColmapBuild) -> Option<AnalysisNote> {
    let path = install.executable(build);
    if !path.is_absolute() {
        return Some(AnalysisNote::ColmapMissing);
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(AnalysisNote::ColmapMissing);
        }
        Err(_) => return Some(AnalysisNote::ColmapMismatch),
    };
    let sha: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (sha != install.pinned_sha256(build)).then_some(AnalysisNote::ColmapMismatch)
}

/// Both builds against the pin: a missing one first, then a changed one, then a pin of another
/// release than the pose-prior schema this build writes. Reads both executables.
pub(crate) fn check(install: &ColmapInstall) -> Result<(), AnalysisNote> {
    let found = [ColmapBuild::Cuda, ColmapBuild::Cpu].map(|build| problem(install, build));
    for note in [AnalysisNote::ColmapMissing, AnalysisNote::ColmapMismatch] {
        if found.contains(&Some(note)) {
            return Err(note);
        }
    }
    if install.pin.version != COLMAP_VERSION {
        return Err(AnalysisNote::ColmapSchemaUnknown);
    }
    Ok(())
}

impl From<AnalysisNote> for ColmapCheck {
    fn from(note: AnalysisNote) -> ColmapCheck {
        match note {
            AnalysisNote::ColmapMissing => ColmapCheck::Missing,
            AnalysisNote::ColmapMismatch => ColmapCheck::Mismatch,
            _ => ColmapCheck::SchemaUnknown,
        }
    }
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The archive path of a photo COLMAP knows as `<device>/<sortie>/<generation>/<path>`.
pub(crate) fn archive_name(image: &str) -> String {
    let mut parts = image.splitn(4, '/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(device), Some(sortie), Some(generation), Some(path)) => {
            format!("{device}/{sortie}/g{generation}/{path}")
        }
        _ => image.to_owned(),
    }
}

/// The image name of an archive path, the inverse of [`archive_name`].
fn image_name(archived: &str) -> String {
    let mut parts = archived.splitn(4, '/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(device), Some(sortie), Some(generation), Some(path)) => {
            let generation = generation.strip_prefix('g').unwrap_or(generation);
            format!("{device}/{sortie}/{generation}/{path}")
        }
        _ => archived.to_owned(),
    }
}

/// `image_list.txt` and the `project.ini` of `step`, written into its work directory.
pub(crate) fn write_step_files(step: &SfmStep, archive_root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(&step.work_dir)?;
    let list: String = step
        .images
        .iter()
        .map(|image| format!("{}\n", archive_name(image)))
        .collect();
    std::fs::write(step.work_dir.join(IMAGE_LIST), list)?;
    std::fs::create_dir_all(step.work_dir.join(SPARSE))?;
    std::fs::write(&step.project_ini, render_ini(step, archive_root))
}

/// The options of one subcommand of the pinned COLMAP. A throttled step sets every `use_gpu` key
/// to 0, and runs the CPU build anyway.
pub(crate) fn render_ini(step: &SfmStep, archive_root: &Path) -> String {
    let work = &step.work_dir;
    let gpu = u8::from(step.use_gpu);
    let threads = step.threads;
    let mut ini = String::new();
    let _ = writeln!(ini, "database_path={}", slash(&work.join(DATABASE)));
    let _ = writeln!(ini, "log_target=stderr");
    match step.subcommand {
        SfmSubcommand::FeatureExtractor => {
            let _ = writeln!(ini, "image_path={}", slash(archive_root));
            let _ = writeln!(ini, "image_list_path={}", slash(&work.join(IMAGE_LIST)));
            let _ = writeln!(ini, "[ImageReader]");
            let _ = writeln!(ini, "single_camera_per_folder=1");
            let _ = writeln!(ini, "[FeatureExtraction]");
            let _ = writeln!(ini, "use_gpu={gpu}");
            let _ = writeln!(ini, "num_threads={threads}");
            let _ = writeln!(ini, "max_image_size={}", step.long_edge_px);
        }
        SfmSubcommand::SpatialMatcher => {
            let _ = writeln!(ini, "[FeatureMatching]");
            let _ = writeln!(ini, "use_gpu={gpu}");
            let _ = writeln!(ini, "num_threads={threads}");
            let _ = writeln!(ini, "[SpatialMatching]");
            let _ = writeln!(ini, "ignore_z=0");
            let _ = writeln!(ini, "max_num_neighbors={}", step.match_neighbors);
        }
        SfmSubcommand::GlobalMapper => {
            let _ = writeln!(ini, "image_path={}", slash(archive_root));
            let _ = writeln!(ini, "output_path={}", slash(&work.join(SPARSE)));
            let _ = writeln!(ini, "[GlobalMapper]");
            let _ = writeln!(ini, "image_list_path={}", slash(&work.join(IMAGE_LIST)));
            let _ = writeln!(ini, "num_threads={threads}");
            let _ = writeln!(ini, "gp_use_gpu={gpu}");
            let _ = writeln!(ini, "ba_ceres_use_gpu={gpu}");
        }
    }
    ini
}

fn subcommand_name(subcommand: SfmSubcommand) -> &'static str {
    match subcommand {
        SfmSubcommand::FeatureExtractor => "feature_extractor",
        SfmSubcommand::SpatialMatcher => "spatial_matcher",
        SfmSubcommand::GlobalMapper => "global_mapper",
    }
}

/// The product's runner: the step's pinned executable through an allowlist of the three
/// subcommands, each `[<subcommand>, --project_path, <existing ini>]`.
pub struct ColmapRunner;

impl SfmRunner for ColmapRunner {
    fn start(&self, step: SfmStep) -> Result<Box<dyn SfmChild>, SfmStartError> {
        let executable =
            Executable::new(step.executable.clone()).ok_or(SfmStartError::NotAllowed)?;
        let commands = [
            SfmSubcommand::FeatureExtractor,
            SfmSubcommand::SpatialMatcher,
            SfmSubcommand::GlobalMapper,
        ]
        .map(|subcommand| AllowedCommand {
            name: subcommand_name(subcommand),
            executable: executable.clone(),
            args: vec![
                Arg::Literal(subcommand_name(subcommand).to_owned()),
                Arg::Literal("--project_path".to_owned()),
                Arg::ExistingFile,
            ],
        });
        let name = subcommand_name(step.subcommand);
        let args = [
            OsString::from(name),
            OsString::from("--project_path"),
            step.project_ini.clone().into_os_string(),
        ];
        match Allowlist::new(commands.into()).spawn_at(name, &args, step.limits, step.priority) {
            Ok(child) => Ok(Box::new(ColmapChild(child))),
            Err(
                cli_sandbox::SpawnError::Start(error) | cli_sandbox::SpawnError::Confine(error),
            ) => Err(SfmStartError::Start(error)),
            Err(_) => Err(SfmStartError::NotAllowed),
        }
    }

    fn extracted(&self, work_dir: &Path) -> Result<u32, SfmReadError> {
        let conn = open_database(work_dir)?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM images JOIN keypoints USING (image_id) WHERE rows > 0",
                [],
                |row| row.get(0),
            )
            .map_err(|error| SfmReadError::Corrupt(error.to_string()))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    fn model(&self, work_dir: &Path) -> Result<SparseModel, SfmReadError> {
        let dir = work_dir.join(SPARSE).join("0");
        if !dir.is_dir() {
            return Err(SfmReadError::Missing);
        }
        let mut model =
            read_sparse(&dir).map_err(|error| SfmReadError::Corrupt(error.to_string()))?;
        for image in &mut model.images {
            image.name = image_name(&image.name);
        }
        Ok(model)
    }

    fn write_priors(&self, work_dir: &Path, priors: &[PosePrior]) -> Result<(), SfmReadError> {
        let conn = open_database(work_dir)?;
        let mut statement = conn
            .prepare(
                "INSERT OR REPLACE INTO pose_priors (pose_prior_id, corr_data_id, corr_sensor_id,
                     corr_sensor_type, position, position_covariance, gravity, coordinate_system)
                 SELECT image_id, image_id, camera_id, 0, ?2, ?3, NULL, 0 FROM images
                     WHERE name = ?1",
            )
            .map_err(|error| SfmReadError::Corrupt(error.to_string()))?;
        for prior in priors {
            let position: Vec<u8> = prior
                .lat_lon_h
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            let (h, v) = (prior.sigma_m.0.powi(2), prior.sigma_m.1.powi(2));
            let covariance: Vec<u8> = [h, 0.0, 0.0, 0.0, h, 0.0, 0.0, 0.0, v]
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect();
            statement
                .execute(params![archive_name(&prior.image), position, covariance])
                .map_err(|error| SfmReadError::Corrupt(error.to_string()))?;
        }
        Ok(())
    }
}

/// Where a photo was taken, for the spatial matcher: WGS84 latitude, longitude and height above
/// the ellipsoid, with the horizontal and vertical sigma.
#[derive(Debug, Clone, PartialEq)]
pub struct PosePrior {
    pub image: String,
    pub lat_lon_h: [f64; 3],
    pub sigma_m: (f64, f64),
}

fn open_database(work_dir: &Path) -> Result<Connection, SfmReadError> {
    let path: PathBuf = work_dir.join(DATABASE);
    if !path.is_file() {
        return Err(SfmReadError::Missing);
    }
    Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| SfmReadError::Corrupt(error.to_string()))
}

struct ColmapChild(Sandboxed);

impl SfmChild for ColmapChild {
    fn id(&self) -> Option<u32> {
        self.0.id()
    }

    fn wait(&mut self) -> BoxFuture<'_, StepExit> {
        Box::pin(async move {
            match self.0.wait().await {
                Ok(Exit::Exited(status)) if status.success() => StepExit::Success,
                Ok(Exit::Exited(status)) => StepExit::Failed {
                    code: status.code(),
                },
                Ok(Exit::TimedOut) => StepExit::TimedOut,
                Ok(Exit::OverMemory) => StepExit::OverMemory,
                Err(_) => StepExit::Failed { code: None },
            }
        })
    }

    fn kill(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.0.kill().await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field_analysis::{Limits, Priority};

    fn step(subcommand: SfmSubcommand, use_gpu: bool) -> SfmStep {
        SfmStep {
            subcommand,
            build: if use_gpu {
                ColmapBuild::Cuda
            } else {
                ColmapBuild::Cpu
            },
            executable: PathBuf::from("/opt/colmap/bin/colmap.exe"),
            project_ini: PathBuf::from("/data/field-analysis/7/project.ini"),
            work_dir: PathBuf::from("/data/field-analysis/7"),
            images: vec!["dx-1/3-x/2/photos/0001.jpg".to_owned()],
            threads: 4,
            use_gpu,
            priority: Priority::BelowNormal,
            limits: Limits::default(),
            long_edge_px: 1000,
            match_neighbors: 15,
        }
    }

    #[test]
    fn colmap_ini_renders_limits() {
        let root = Path::new("/data/sorties");
        for subcommand in [
            SfmSubcommand::FeatureExtractor,
            SfmSubcommand::SpatialMatcher,
            SfmSubcommand::GlobalMapper,
        ] {
            let throttled = render_ini(&step(subcommand, false), root);
            assert!(throttled.contains("use_gpu=0"), "{throttled}");
            assert!(!throttled.contains("use_gpu=1"), "{throttled}");
            assert!(throttled.contains("num_threads=4"), "{throttled}");
            assert!(render_ini(&step(subcommand, true), root).contains("use_gpu=1"));
        }
        let extract = render_ini(&step(SfmSubcommand::FeatureExtractor, false), root);
        assert!(extract.contains("image_list_path=/data/field-analysis/7/image_list.txt"));
        assert!(extract.contains("image_path=/data/sorties"));
        assert!(extract.contains("max_image_size=1000"));
        let matcher = render_ini(&step(SfmSubcommand::SpatialMatcher, false), root);
        assert!(matcher.contains("max_num_neighbors=15"));
        assert!(
            !matcher.contains("image_path"),
            "an option the matcher refuses"
        );
    }

    #[test]
    fn image_names_map_to_archive_paths_and_back() {
        let image = "dx-1/3-x/2/photos/0001.jpg";
        assert_eq!(archive_name(image), "dx-1/3-x/g2/photos/0001.jpg");
        assert_eq!(image_name(&archive_name(image)), image);
    }

    #[test]
    fn the_pin_file_names_a_version_and_both_builds() {
        let sha = "a".repeat(64);
        let text = format!(
            "# comment\nversion 4.0.4\ncuda {sha}\ncpu {}\n",
            "B".repeat(64)
        );
        let pin = ColmapPin::parse(&text).unwrap();
        assert_eq!(pin.version, "4.0.4");
        assert_eq!(pin.cpu_sha256, "b".repeat(64));
        assert!(ColmapPin::parse("version 4.0.4\ncuda short\ncpu short\n").is_none());
        assert!(
            ColmapPin::parse(&format!("version 1\nversion 2\ncuda {sha}\ncpu {sha}")).is_none()
        );
        let pinned = include_str!("../../../../deploy/windows/colmap.version");
        assert_eq!(ColmapPin::parse(pinned).unwrap().version, COLMAP_VERSION);
    }
}
