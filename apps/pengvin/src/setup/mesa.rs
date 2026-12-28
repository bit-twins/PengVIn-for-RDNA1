use std::ffi::{CStr, CString};
use pengvin_core::config::en;
use std::fs::File;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use pengvin_core::mesa::{COMMIT, TAG, Driver, foreign, part_for};
use pengvin_gpu::vk::ffi::VK_UNIFIED_MEMORY_ABI_VERSION_PENGVIN;
use pengvin_shader::NUMBERED_VERSION;
use serde::{Deserialize, Serialize};

use super::tool::{self, Need, llvm_module, module, tool};
use crate::run::Reporter;
use crate::run::failure::{At, Failure};
use crate::settings::{Family, Settings};

const URL: &str = "https://gitlab.freedesktop.org/mesa/mesa.git";
const PATCH: &[u8] = include_bytes!("../../../../patches/mesa.patch");
const APPLIED: &str = ".git/pengvin-applied";
const BUILT: &str = ".pengvin.json";
const REFUSED: &str = ".pengvin-refused";
const PYTHON_MODULES: [&str; 4] = ["meson", "mako", "pyyaml", "packaging"];
const MESON: &str = "mesonbuild.mesonmain";
const WITHOUT_SHADERS: [&str; 17] = [
    ":(exclude)src/amd/vulkan/pengvin_probe.h",
    ":(exclude)src/amd/vulkan/radv_cmd_buffer.c",
    ":(exclude)src/amd/vulkan/radv_cs.c",
    ":(exclude)src/amd/vulkan/radv_device_memory.c",
    ":(exclude)src/amd/vulkan/radv_pengvin_probe.*",
    ":(exclude)src/amd/vulkan/radv_pv_*",
    ":(exclude)src/amd/vulkan/radv_queue.c",
    ":(exclude)src/amd/vulkan/winsys",
    ":(exclude)src/util/meson.build",
    ":(exclude)src/util/ralloc.c",
    ":(exclude)src/util/region.*",
    ":(exclude)src/vulkan/runtime/vk_frame_pacer.c",
    ":(exclude)src/vulkan/runtime/vk_log.c",
    ":(exclude)src/vulkan/runtime/vk_meta.c",
    ":(exclude)src/vulkan/runtime/vk_pipeline.c",
    ":(exclude)src/vulkan/runtime/vk_shader.c",
    ":(exclude)src/vulkan/wsi",
];
const UNSET: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
];
const GIT: [Need; 1] = [tool("git", "git", "git", "git")];
const NEEDS: [Need; 22] = [
    tool("git", "git", "git", "git"),
    tool("python3", "python", "python3", "python3 python3-venv"),
    tool("cc", "gcc", "gcc", "gcc"),
    tool("c++", "gcc", "gcc-c++", "g++"),
    tool("pkg-config", "pkgconf", "pkgconf-pkg-config", "pkg-config"),
    tool("ninja", "ninja", "ninja-build", "ninja-build"),
    tool("glslangValidator", "glslang", "glslang", "glslang-tools"),
    tool("make", "make", "make", "make"),
    tool("flex", "flex", "flex", "flex"),
    tool("bison", "bison", "bison", "bison"),
    module("xcb", "libxcb", "libxcb-devel", "libxcb1-dev"),
    module("xcb-randr", "libxcb", "libxcb-devel", "libxcb-randr0-dev"),
    module("x11-xcb", "libx11", "libX11-devel", "libx11-xcb-dev"),
    module("xcb-dri3 >= 1.13", "libxcb", "libxcb-devel", "libxcb-dri3-dev"),
    module("xcb-present >= 1.13", "libxcb", "libxcb-devel", "libxcb-present-dev"),
    module("xcb-shm", "libxcb", "libxcb-devel", "libxcb-shm0-dev"),
    module("xcb-sync", "libxcb", "libxcb-devel", "libxcb-sync-dev"),
    module("xshmfence >= 1.1", "libxshmfence", "libxshmfence-devel", "libxshmfence-dev"),
    module("xcb-xfixes", "libxcb", "libxcb-devel", "libxcb-xfixes0-dev"),
    module("xrandr >= 1.3", "libxrandr", "libXrandr-devel", "libxrandr-dev"),
    module("wayland-client >= 1.18", "wayland", "wayland-devel", "libwayland-dev"),
    module("wayland-server >= 1.18", "wayland", "wayland-devel", "libwayland-dev"),
];

fn requirements(driver: Driver) -> Vec<Need> {
    let mut needs = Vec::from(NEEDS);
    if driver == Driver::Nvk {
        needs.extend([
            tool("rustc", "rust", "rust", "rustc"),
            tool("bindgen", "rust-bindgen", "bindgen-cli", "bindgen"),
            tool("cbindgen", "cbindgen", "cbindgen", "cbindgen"),
            tool("llvm-config", "llvm clang", "llvm-devel clang-devel", "llvm-dev libclang-dev libclang-cpp-dev"),
            module("libelf", "libelf", "elfutils-libelf-devel", "libelf-dev"),
            llvm_module("LLVMSPIRVLib", "llvm spirv-llvm-translator", "llvm-devel spirv-llvm-translator-devel", "libllvmspirvlib-*-dev"),
            module("SPIRV-Tools", "spirv-tools", "spirv-tools-devel", "spirv-tools-dev|spirv-tools"),
        ]);
    }
    needs
}

/// What this system lacks to build a driver.
pub fn missing(driver: Driver) -> Option<String> {
    tool::missing(&requirements(driver))
}

fn replace(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).at(dir.display())?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).at(dir.display())?;
    temp.write_all(bytes).at(path.display())?;
    temp.persist(path).map_err(|error| error.error).at(path.display())?;
    Ok(())
}

/// The patch a driver was built from. Installs from before the drivers had one each hold the second, over all of it.
fn pins(driver: Driver, patch: &[u8]) -> [String; 2] {
    [part_for(driver, patch).as_slice(), patch].map(|patch| format!("{COMMIT} {}", tool::sha256(patch)))
}

/// The pin recorded in the build marker of a driver built from this version's patch.
pub fn expected_pin(driver: Driver) -> String {
    let [own, _] = pins(driver, PATCH);
    own
}

fn stale_warning(driver: Driver) -> String {
    format!(
        "Mesa patch pin stale: the bundled {} was built from a different patch; run `pengvin setup mesa` to rebuild (no automatic rebuild)",
        driver.name()
    )
}

fn unknown_warning(driver: Driver) -> String {
    format!(
        "Mesa patch pin unknown: the bundled {} has no readable build pin; run `pengvin setup mesa` to rebuild (no automatic rebuild)",
        driver.name()
    )
}

fn not_bundled_warning(driver: Driver) -> String {
    format!(
        "Mesa patch pin not-bundled: the active Vulkan driver is not the bundled {}; the bundled patch pin does not apply",
        driver.name()
    )
}

/// The Mesa patch pin state of a bundled Mesa driver. It is read-only: a stale, unknown
/// or not-bundled state never rebuilds Mesa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MesaPinStatus {
    Match,
    Stale,
    Unknown,
    NotBundled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MesaPinReport {
    pub status: MesaPinStatus,
    pub expected: Option<String>,
    pub built: Option<String>,
    pub warning: Option<String>,
}

fn fits(driver: Driver, abi: Option<u32>, shader_modules: Option<u32>) -> bool {
    abi == Some(VK_UNIFIED_MEMORY_ABI_VERSION_PENGVIN)
        && match driver {
            Driver::Radv => true,
            Driver::Nvk => shader_modules.is_some_and(|newest| newest >= NUMBERED_VERSION),
        }
}

#[derive(Serialize, Deserialize)]
struct Built {
    tree: String,
    pin: Option<String>,
    options: Option<String>,
    probe_schema: Option<u64>,
    abi: Option<u32>,
    shader_modules: Option<u32>,
}

impl Built {
    /// The source can be ahead of the driver, or behind it, by a change that is only the other driver's.
    fn of(&self, source: &Source, driver: Driver, patch: &[u8]) -> bool {
        let pinned = || self.pin.as_ref().is_some_and(|built| pins(driver, patch).contains(built));
        self.options.as_deref() == Some(driver.options().as_str())
            && match source {
                Source::Missing => false,
                Source::Outdated => pinned(),
                Source::Patched(tree) => self.tree == *tree || pinned(),
                Source::Edited(tree) => self.tree == *tree && self.fits(driver),
            }
    }

    fn fits(&self, driver: Driver) -> bool {
        fits(driver, self.abi, self.shader_modules)
    }

    fn outdated(&self, driver: Driver, patch: &[u8]) -> Option<&'static str> {
        match &self.pin {
            Some(built) if !pins(driver, patch).contains(built) => {
                return Some("from another Mesa patch than this pengvin carries");
            }
            None if !self.fits(driver) => return Some("from changed Mesa source that does not work with this pengvin"),
            _ => {}
        }
        if self.options.as_deref() != Some(driver.options().as_str()) {
            return Some("with other compiler options than this pengvin gives it");
        }
        None
    }

    /// The Mesa commit and patch it came from, shortened, and whether they and its options are this build's.
    /// Nothing for a tree with changes of its own.
    fn identity(&self, driver: Driver, patch: &[u8]) -> Option<Identity> {
        let (commit, patch_sha) = self.pin.as_deref()?.split_once(' ')?;
        let hex = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !hex(commit) || !hex(patch_sha) {
            return None;
        }
        fn short(hash: &str) -> &str {
            &hash[..hash.len().min(12)]
        }
        Some(Identity {
            pin: format!("mesa {} patch {}", short(commit), short(patch_sha)),
            current: self.outdated(driver, patch).is_none(),
        })
    }
}

/// What setup built the patched RADV from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub pin: String,
    pub current: bool,
}

enum Source {
    Missing,
    Outdated,
    Patched(String),
    Edited(String),
}

struct Configured {
    source: PathBuf,
    build: PathBuf,
    prefix: PathBuf,
}

struct Scratch {
    dir: tempfile::TempDir,
}

impl Scratch {
    fn new() -> Result<Self, Failure> {
        let dir = tempfile::tempdir().at("a temporary folder")?;
        std::fs::create_dir(dir.path().join("objects")).at(dir.path().display())?;
        std::fs::write(dir.path().join("patch"), PATCH).at(dir.path().display())?;
        Ok(Self { dir })
    }

    fn patch(&self) -> PathBuf {
        self.dir.path().join("patch")
    }

    fn index(&self) -> PathBuf {
        self.dir.path().join("index")
    }
}

fn same(a: &Path, b: &Path) -> bool {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    real(a) == real(b)
}

fn load_failure(driver: &Path) -> Option<String> {
    let path = CString::new(driver.as_os_str().as_bytes()).ok()?;
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if !handle.is_null() {
        unsafe { libc::dlclose(handle) };
        return None;
    }
    let error = unsafe { libc::dlerror() };
    if error.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned())
}

fn source_failure(why: String) -> Failure {
    Failure::Source(format!("mesa: {why}"))
}

pub struct Mesa {
    driver: Driver,
    source: PathBuf,
    build: PathBuf,
    install: PathBuf,
    venv: PathBuf,
    log: PathBuf,
    icd: PathBuf,
}

impl Mesa {
    pub fn of(settings: &Settings) -> Self {
        let choice = crate::run::driver::Driver::preferred(settings, &pengvin_core::gpu::gpus());
        let own = match choice.family {
            Family::Radv => Driver::Radv,
            Family::Nvidia => Driver::Nvk,
        };
        Self::for_driver(settings, choice.mesa(settings).unwrap_or(own))
    }

    pub fn driver(&self) -> Driver {
        self.driver
    }

    pub fn for_driver(settings: &Settings, driver: Driver) -> Self {
        let deps = &settings.paths.deps;
        let (build, install, icd) = match driver {
            Driver::Radv => (deps.join("mesa/build"), settings.paths.radv(), settings.paths.radv_icd()),
            Driver::Nvk => (deps.join("nvk-build"), settings.paths.nvk(), settings.paths.nvk_icd()),
        };
        Self {
            driver,
            source: deps.join("mesa"),
            build,
            install,
            venv: deps.join("venv"),
            log: deps.join("mesa.log"),
            icd,
        }
    }

    fn other_present(&self, settings: &Settings) -> bool {
        let (other_install, other_build) = match self.driver {
            Driver::Radv => (settings.paths.nvk(), settings.paths.deps.join("nvk-build")),
            Driver::Nvk => (settings.paths.radv(), settings.paths.deps.join("mesa/build")),
        };
        other_install.symlink_metadata().is_ok() || other_build.symlink_metadata().is_ok()
    }

    fn own_source(&self) -> bool {
        if !self.source.join(".git").is_dir() || !self.source.join(APPLIED).is_file() {
            return false;
        }
        if self.rev("refs/stash").is_some() {
            return false;
        }
        let mut branches = self.git();
        branches.args(["for-each-ref", "--format=%(refname)", "refs/heads"]).stderr(Stdio::null());
        if !tool::output(branches).is_ok_and(|out| out.is_empty()) {
            return false;
        }
        let Ok(applied) = std::fs::read_to_string(self.source.join(APPLIED)) else {
            return false;
        };
        let applied = applied.trim();
        if applied.is_empty() {
            return false;
        }
        let Ok(scratch) = Scratch::new() else {
            return false;
        };
        let Ok(tree) = self.working_tree(&scratch) else {
            return false;
        };
        if tree != applied || self.rev("HEAD^{tree}").as_deref() == Some(tree.as_str()) {
            return false;
        }
        if !matches!(self.source(), Ok(Source::Patched(_) | Source::Outdated)) {
            return false;
        }
        let mut status = self.git();
        status.args(["status", "--porcelain", "--untracked-files=normal"]).stderr(Stdio::null());
        let Ok(porcelain) = tool::output(status) else {
            return false;
        };
        porcelain.lines().all(|line| {
            let Some(path) = line.strip_prefix("?? ") else {
                return true;
            };
            path == "build/" || path == "subprojects/" || path.starts_with("subprojects/")
        })
    }

    fn own_venv(&self) -> bool {
        self.venv.join("bin/meson").symlink_metadata().is_ok()
    }

    pub fn removal_plan(&self, settings: &Settings) -> (Vec<PathBuf>, Option<PathBuf>) {
        let mut paths = Vec::new();
        let mut kept_source = None;
        if self.install.symlink_metadata().is_ok() {
            paths.push(self.install.clone());
        }
        if self.build.symlink_metadata().is_ok() {
            paths.push(self.build.clone());
        }
        if !self.other_present(settings) {
            if self.own_source() {
                paths.push(self.source.clone());
            } else if self.source.symlink_metadata().is_ok() {
                kept_source = Some(self.source.clone());
            }
            if !paths.is_empty() {
                if self.own_venv() {
                    paths.push(self.venv.clone());
                }
                if self.log.symlink_metadata().is_ok() {
                    paths.push(self.log.clone());
                }
            }
        }
        (paths, kept_source)
    }

    pub fn removable(&self, settings: &Settings) -> bool {
        self.install.symlink_metadata().is_ok()
            || self.build.symlink_metadata().is_ok()
            || (!self.other_present(settings) && self.own_source())
    }

    pub fn remove(&self, settings: &Settings, reporter: &Reporter) -> Result<(), Failure> {
        let (paths, kept_source) = self.removal_plan(settings);
        for path in &paths {
            super::remove_path(path)?;
        }
        if let Some(source) = kept_source && !paths.is_empty() {
            reporter.note(&format!(
                "mesa: kept {} (not managed by PengVIn or has local changes)",
                source.display()
            ));
        }
        Ok(())
    }

    fn git(&self) -> Command {
        let mut git = Command::new("git");
        for name in UNSET {
            git.env_remove(name);
        }
        git.arg("--git-dir")
            .arg(self.source.join(".git"))
            .arg("--work-tree")
            .arg(&self.source)
            .args(["-c", "advice.detachedHead=false"])
            .current_dir(&self.source);
        git
    }

    fn scratch(&self, scratch: &Scratch) -> Command {
        let mut git = self.git();
        git.env("GIT_INDEX_FILE", scratch.index())
            .env("GIT_OBJECT_DIRECTORY", scratch.dir.path().join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", self.source.join(".git/objects"));
        git
    }

    fn rev(&self, name: &str) -> Option<String> {
        let mut git = self.git();
        git.args(["rev-parse", "-q", "--verify", name]).stderr(Stdio::null());
        tool::output(git).ok()
    }

    fn working_tree(&self, scratch: &Scratch) -> Result<String, Failure> {
        let index = self.source.join(".git/index");
        if index.is_file() {
            std::fs::copy(&index, scratch.index()).at(index.display())?;
        } else {
            let _ = std::fs::remove_file(scratch.index());
        }
        let mut add = self.scratch(scratch);
        add.args(["add", "-u"]);
        tool::output(add).map_err(source_failure)?;
        let mut write = self.scratch(scratch);
        write.arg("write-tree");
        tool::output(write).map_err(source_failure)
    }

    fn patched_tree(&self, scratch: &Scratch) -> Result<String, Failure> {
        let mut read = self.scratch(scratch);
        read.args(["read-tree", COMMIT]);
        tool::output(read).map_err(source_failure)?;
        let mut apply = self.scratch(scratch);
        apply.args(["apply", "--cached"]).arg(scratch.patch());
        tool::output(apply).map_err(|why| source_failure(format!("this build's patch does not apply to {TAG}: {why}")))?;
        let mut write = self.scratch(scratch);
        write.arg("write-tree");
        tool::output(write).map_err(source_failure)
    }

    fn source(&self) -> Result<Source, Failure> {
        if !self.source.join(".git").is_dir() {
            return Ok(Source::Missing);
        }
        let Some(head) = self.rev("HEAD^{commit}") else {
            return Ok(Source::Missing);
        };
        let scratch = Scratch::new()?;
        let tree = self.working_tree(&scratch)?;
        let applied = std::fs::read_to_string(self.source.join(APPLIED)).ok();
        let ours = self.rev("HEAD^{tree}").as_deref() == Some(&tree) || applied.as_deref().map(str::trim) == Some(&tree);
        if head != COMMIT {
            if ours {
                return Ok(Source::Outdated);
            }
            return Err(source_failure(format!(
                "{} is at another commit than {TAG} and has changes of its own: set them aside with git stash, or drop them with git reset --hard, then run this again",
                self.source.display()
            )));
        }
        if tree == self.patched_tree(&scratch)? {
            return Ok(Source::Patched(tree));
        }
        Ok(if ours { Source::Outdated } else { Source::Edited(tree) })
    }

    fn built(&self) -> Option<Built> {
        if !self.icd.is_file() {
            return None;
        }
        serde_json::from_str(&std::fs::read_to_string(self.install.join(BUILT)).ok()?).ok()
    }

    fn load_failure(&self) -> Option<String> {
        load_failure(&crate::run::driver::library_of(&self.icd)?)
    }

    fn probe_schema(&self) -> Option<u64> {
        let header = std::fs::read_to_string(self.source.join("src/amd/vulkan/pengvin_probe.h")).ok()?;
        let value = header.lines().find_map(|line| line.strip_prefix("#define PV_SCHEMA 0x"))?;
        u64::from_str_radix(value.trim_end_matches("ull"), 16).ok()
    }

    fn defined(&self, header: &str, name: &str) -> Option<u32> {
        let header = std::fs::read_to_string(self.source.join(header)).ok()?;
        let value = header.lines().find_map(|line| line.strip_prefix("#define ")?.strip_prefix(name)?.strip_prefix(' '))?;
        value.trim().trim_end_matches('u').parse().ok()
    }

    fn abi(&self) -> Option<u32> {
        self.defined("src/vulkan/runtime/vk_unified_memory.h", "VK_UNIFIED_MEMORY_ABI_VERSION_PENGVIN")
    }

    fn shader_modules(&self) -> Option<u32> {
        self.defined("src/compiler/spirv/pvir.h", "PVIR_VERSION")
    }

    fn source_fits(&self) -> bool {
        fits(self.driver, self.abi(), self.shader_modules())
    }

    fn record(&self, tree: &str, patched: bool) -> Result<(), Failure> {
        let built = Built {
            tree: tree.to_owned(),
            pin: patched.then(|| { let [own, _] = pins(self.driver, PATCH); own }),
            options: Some(self.driver.options()),
            probe_schema: self.probe_schema(),
            abi: self.abi(),
            shader_modules: self.shader_modules(),
        };
        let path = self.install.join(BUILT);
        replace(&path, &serde_json::to_vec(&built).unwrap())
    }

    fn fetch(&self, reporter: &Reporter) -> Result<(), Failure> {
        reporter.note(&format!("mesa: fetching {TAG}"));
        let mut fetch = self.git();
        fetch
            .args(["fetch", "--depth", "1", if reporter.terminal() || reporter.listens() { "--progress" } else { "-q" }, URL])
            .arg(format!("refs/tags/{TAG}"));
        tool::fetched(&mut fetch, "Mesa", reporter).map_err(|why| Failure::Fetch(format!("mesa: could not fetch {TAG}: {why}")))?;
        let fetched = self.rev("FETCH_HEAD^{commit}").unwrap_or_default();
        if fetched != COMMIT {
            return Err(Failure::Fetch(format!(
                "mesa: {URL} has {TAG} at {fetched}, not at the {COMMIT} this build pins"
            )));
        }
        Ok(())
    }

    fn patch(&self, reporter: &Reporter) -> Result<String, Failure> {
        std::fs::create_dir_all(&self.source).at(self.source.display())?;
        if !self.source.join(".git").is_dir() {
            let mut init = Command::new("git");
            init.args(["init", "-q"]).arg(&self.source);
            tool::output(init).map_err(source_failure)?;
        }
        if self.rev(&format!("{COMMIT}^{{commit}}")).is_none() {
            self.fetch(reporter)?;
        }
        reporter.note(&format!("mesa: patching {}", self.source.display()));
        if self.rev("HEAD^{commit}").is_some() {
            let mut reset = self.git();
            reset.args(["reset", "-q", "--hard"]);
            tool::output(reset).map_err(source_failure)?;
        }
        let mut checkout = self.git();
        checkout.args(["checkout", "-q", "--detach", COMMIT]);
        tool::output(checkout).map_err(source_failure)?;
        // Meson keeps a subproject it already unpacked, even when the patch changes its wrap, and a
        // build configured with one cannot unpack it again.
        let mut clean = self.git();
        clean.args(["clean", "-fdx", "-e", "/subprojects/packagecache", "--", "subprojects"]);
        let removed = tool::output(clean).map_err(source_failure)?;
        if !removed.is_empty() && self.build.exists() {
            std::fs::remove_dir_all(&self.build).at(self.build.display())?;
        }
        let scratch = Scratch::new()?;
        let mut apply = self.git();
        apply.args(["apply", "--index"]).arg(scratch.patch());
        tool::output(apply).map_err(|why| source_failure(format!("this build's patch does not apply to {TAG}: {why}")))?;
        let tree = self.working_tree(&scratch)?;
        let applied = self.source.join(APPLIED);
        std::fs::write(&applied, &tree).at(applied.display())?;
        Ok(tree)
    }

    fn set_aside(&self, reporter: &Reporter) -> Result<(), Failure> {
        let at = self.source.display();
        let mut stash = self.git();
        stash.args(["stash", "push", "-q", "-m", "Set aside by PengVIn: too old for this version"]);
        tool::output(stash).map_err(source_failure)?;
        reporter.note(&format!("mesa: {at} had changes too old for this version: git stash there keeps them"));
        Ok(())
    }

    fn build_id(&self) -> Result<String, Failure> {
        let mut diff = self.git();
        diff.args([
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "diff.noprefix=false",
            "diff",
            "--full-index",
            "--no-color",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
            "--",
            ".",
        ])
        .args(WITHOUT_SHADERS)
        .args(foreign(Driver::Radv).iter().map(|path| format!(":(exclude){path}")));
        let diff = tool::bytes(diff).map_err(source_failure)?;
        Ok(tool::sha1(&[TAG.as_bytes(), b"\n", &diff]))
    }

    fn configured(&self) -> Option<Configured> {
        if !self.build.join("build.ninja").is_file() {
            return None;
        }
        let json = |name: &str| -> Option<serde_json::Value> {
            serde_json::from_str(&std::fs::read_to_string(self.build.join("meson-info").join(name)).ok()?).ok()
        };
        let info = json("meson-info.json")?;
        let options = json("intro-buildoptions.json")?;
        let option = |name: &str| {
            let found = options.as_array()?.iter().find(|option| option["name"] == name)?;
            Some(found["value"].as_str()?.to_owned())
        };
        Some(Configured {
            source: PathBuf::from(info["directories"]["source"].as_str()?),
            build: PathBuf::from(info["directories"]["build"].as_str()?),
            prefix: PathBuf::from(option("prefix")?),
        })
    }

    fn interpreter(&self) -> Command {
        let bin = self.venv.join("bin");
        let mut command = Command::new(bin.join("python3"));
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Ok(path) = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))) {
            command.env("PATH", path);
        }
        command
    }

    fn module(&self, name: &str) -> Command {
        let mut command = self.interpreter();
        command.args(["-m", name]);
        command
    }

    fn failed(&self, why: String) -> String {
        format!("mesa: {why}\nthe whole log: {}", self.log.display())
    }

    fn python(&self, log: &mut File, reporter: &Reporter) -> Result<(), Failure> {
        let mut probe = self.interpreter();
        probe
            .args(["-c", "import mesonbuild, mako, yaml, packaging"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if probe.status().is_ok_and(|status| status.success()) {
            return Ok(());
        }
        reporter.note(&format!("mesa: getting meson into {}", self.venv.display()));
        let mut venv = Command::new("python3");
        venv.args(["-m", "venv"]).arg(&self.venv);
        tool::logged(venv, log, "mesa", reporter).map_err(|why| Failure::Requirement(self.failed(why)))?;
        let mut pip = self.module("pip");
        pip.args(["install", "-q", "--disable-pip-version-check"]).args(PYTHON_MODULES);
        tool::logged(pip, log, "mesa", reporter).map_err(|why| Failure::Fetch(self.failed(why)))
    }

    fn build(&self, log: &mut File, reporter: &Reporter, pkg: tool::PkgConfig) -> Result<(), Failure> {
        let id = self.build_id()?;
        let ours = self.configured().is_some_and(|configured| {
            same(&configured.source, &self.source) && same(&configured.build, &self.build) && same(&configured.prefix, &self.install)
        });
        let failed = |why: String| Failure::Build(self.failed(why));
        let mut meson = self.module(MESON);
        pkg.apply(&mut meson);
        if ours {
            let paths = serde_json::to_string(&pkg.paths()).map_err(|err| failed(err.to_string()))?;
            meson.arg("configure").arg(&self.build).arg("--clearcache").arg(format!("-Dpkg_config_path={paths}"));
        } else {
            if self.build.exists() {
                std::fs::remove_dir_all(&self.build).at(self.build.display())?;
            }
            reporter.note("mesa: configuring");
            meson.arg("setup").arg(&self.build).arg(&self.source).arg("--prefix").arg(&self.install);
        }
        meson.args(self.driver.meson(&id));
        tool::logged(meson, log, "mesa", reporter).map_err(failed)?;
        reporter.note(&format!("mesa: building, log in {}", self.log.display()));
        let mut install = self.module(MESON);
        pkg.apply(&mut install);
        install.arg("install").arg("-C").arg(&self.build);
        tool::logged(install, log, "mesa", reporter).map_err(failed)?;
        if !self.icd.is_file() {
            return Err(failed(format!("the build left no {}", self.icd.display())));
        }
        if let Some(why) = self.load_failure() {
            return Err(failed(format!("the driver built does not load: {why}")));
        }
        Ok(())
    }

    pub fn plan(&self) -> Result<String, Failure> {
        let source = self.source()?;
        let built = self.built();
        let broken = built.as_ref().and_then(|_| self.load_failure());
        let current = broken.is_none() && built.as_ref().is_some_and(|built| built.of(&source, self.driver, PATCH));
        let (at, to) = (self.source.display(), self.install.display());
        let text = match &source {
            Source::Patched(_) | Source::Outdated if current => {
                return Ok(format!("current in {to}: {TAG} with this build's patch"));
            }
            Source::Edited(_) if current => {
                return Ok(format!("current in {to}: built from {at} as it is, which has changes the patch does not"));
            }
            Source::Missing => format!("would fetch {TAG} into {at}, patch it and build it into {to}"),
            Source::Outdated => format!("would bring {at} to {TAG} with this build's patch and build it into {to}"),
            Source::Patched(_) => match &broken {
                Some(why) => format!("would build {at} into {to} again: the driver there does not load: {why}"),
                None => format!("would build {at} into {to}"),
            },
            Source::Edited(_) if self.source_fits() => {
                format!("would build {at} as it is, which has changes the patch does not, into {to}")
            }
            Source::Edited(_) => {
                format!("would set aside the changes in {at}, too old for this version, with git stash, and build {TAG} with this build's patch into {to}")
            }
        };
        Ok(match missing(self.driver) {
            Some(missing) => format!("{text}\n{missing}"),
            None => text,
        })
    }

    pub fn run(&self, reporter: &Reporter) -> Result<(), Failure> {
        tool::require("mesa", &GIT)?;
        let source = self.source()?;
        let mut built = self.built();
        let (at, to) = (self.source.display(), self.install.display());
        if built.is_some()
            && let Some(why) = self.load_failure()
        {
            reporter.installing(match self.driver {
                Driver::Radv => en("Rebuilding Patched RADV after a system update…"),
                Driver::Nvk => en("Rebuilding Patched NVK after a system update…"),
            });
            reporter.note(&format!("mesa: the driver in {to} does not load: {why}"));
            built = None;
            if self.build.exists() {
                std::fs::remove_dir_all(&self.build).at(self.build.display())?;
            }
        } else if built.as_ref().is_some_and(|built| built.outdated(self.driver, PATCH).is_some()) {
            reporter.installing(match self.driver {
                Driver::Radv => en("Updating Patched RADV for this version…"),
                Driver::Nvk => en("Updating Patched NVK for this version…"),
            });
        }
        match (&source, &built) {
            (Source::Patched(tree), Some(built)) if built.of(&source, self.driver, PATCH) => {
                if built.pin.as_ref() != pins(self.driver, PATCH).first()
                    || built.probe_schema.is_none()
                    || built.abi.is_none()
                    || built.shader_modules.is_none()
                {
                    self.record(tree, true)?;
                }
                reporter.note(&format!("mesa: current in {to}"));
                return Ok(());
            }
            (Source::Outdated, Some(built)) if built.of(&source, self.driver, PATCH) => {
                reporter.note(&format!("mesa: current in {to}"));
                return Ok(());
            }
            (Source::Edited(tree), Some(built)) if built.of(&source, self.driver, PATCH) => {
                if (built.probe_schema.is_none() && self.probe_schema().is_some())
                    || (built.shader_modules.is_none() && self.shader_modules().is_some())
                {
                    self.record(tree, false)?;
                }
                reporter.note(&format!("mesa: current in {to}, built from {at} as it is, which has changes the patch does not"));
                return Ok(());
            }
            _ => {}
        }
        let pkg = tool::require("mesa", &requirements(self.driver))?;
        let (tree, patched) = match source {
            Source::Missing | Source::Outdated => (self.patch(reporter)?, true),
            Source::Patched(tree) => (tree, true),
            Source::Edited(tree) if self.source_fits() => {
                reporter.note(&format!("mesa: {at} has changes the patch does not: building it as it is"));
                (tree, false)
            }
            Source::Edited(_) => {
                self.set_aside(reporter)?;
                (self.patch(reporter)?, true)
            }
        };
        let mut log = File::create(&self.log).at(self.log.display())?;
        self.python(&mut log, reporter)?;
        self.build(&mut log, reporter, pkg)?;
        self.record(&tree, patched)?;
        reporter.note(&format!("mesa: installed in {to}"));
        Ok(())
    }
}

pub enum Installed {
    Missing,
    Broken { why: String },
    Stale,
    Current,
}

impl Mesa {
    pub fn installed(&self) -> Installed {
        let Some(built) = self.built() else {
            return if self.icd.is_file() && self.refused() { Installed::Stale } else { Installed::Missing };
        };
        if let Some(why) = self.load_failure() {
            return Installed::Broken { why };
        }
        if built.outdated(self.driver, PATCH).is_some() { Installed::Stale } else { Installed::Current }
    }

    pub fn place(&self) -> &Path {
        &self.install
    }

    /// The pin recorded by the installed build, if its build marker is readable.
    /// Only reads the marker; it never writes or rebuilds anything.
    pub fn built_pin(&self) -> Option<String> {
        self.built()?.pin.filter(|pin| !pin.trim().is_empty())
    }

    /// Expected versus built Mesa patch pins for this install, classified for this
    /// install's driver (`self.driver`): pins and warnings name that driver.
    /// `bundled` says whether that driver is the active bundled one: an external
    /// or system ICD is `not-bundled`, with neither pin attached. This helper is
    /// read-only and never schedules or runs a Mesa rebuild. Reporting on RADV
    /// specifically must go through `radv_pin_report`, which forces `Driver::Radv`
    /// instead of trusting whichever driver `Mesa::of` picked for this system.
    pub fn pin_report(&self, bundled: bool) -> MesaPinReport {
        if !bundled {
            return MesaPinReport {
                status: MesaPinStatus::NotBundled,
                expected: None,
                built: None,
                warning: Some(not_bundled_warning(self.driver)),
            };
        }
        let pins = pins(self.driver, PATCH);
        let expected = pins[0].clone();
        let Some(built) = self.built_pin() else {
            return MesaPinReport {
                status: MesaPinStatus::Unknown,
                expected: Some(expected),
                built: None,
                warning: Some(unknown_warning(self.driver)),
            };
        };
        // Older installs hold the pin of the whole patch; accept both, as Built::of does.
        if pins.contains(&built) {
            MesaPinReport {
                status: MesaPinStatus::Match,
                expected: Some(expected),
                built: Some(built),
                warning: None,
            }
        } else {
            MesaPinReport {
                status: MesaPinStatus::Stale,
                expected: Some(expected),
                built: Some(built),
                warning: Some(stale_warning(self.driver)),
            }
        }
    }

    /// The RADV-scoped pin report: always `Driver::Radv`, whatever driver
    /// `Mesa::of(settings)` would pick on this system (e.g. NVK on a system
    /// NVIDIA GPU without a built NVK). `bundled` must be true only when the
    /// active Vulkan driver really is the bundled RADV; pass false for an
    /// external, system or non-RADV active driver.
    pub fn radv_pin_report(settings: &Settings, bundled: bool) -> MesaPinReport {
        Self::for_driver(settings, Driver::Radv).pin_report(bundled)
    }

    pub fn title(&self) -> &'static str {
        self.driver.title()
    }

    fn refused(&self) -> bool {
        let [pin, _] = pins(self.driver, PATCH);
        std::fs::read_to_string(self.install.join(REFUSED)).is_ok_and(|last| last == pin)
    }

    pub fn discard(&self) -> Result<bool, Failure> {
        if self.refused() {
            return Ok(false);
        }
        let [pin, _] = pins(self.driver, PATCH);
        super::remove_path(&self.build)?;
        super::remove_path(&self.install.join(BUILT))?;
        replace(&self.install.join(REFUSED), pin.as_bytes())?;
        Ok(true)
    }

    pub fn runs_this_version(&self) -> bool {
        self.load_failure().is_none() && self.built().is_some_and(|built| built.fits(self.driver))
    }
}

pub fn probe_mismatch(settings: &Settings) -> Option<String> {
    let mesa = Mesa::of(settings);
    let schema = mesa.built()?.probe_schema?;
    let expected = pengvin_probe::facts::digest();
    (schema != expected).then(|| format!(
        "profiling: RADV uses probe schema {schema:016x}, expected {expected:016x}. GPU command times and counters will be missing. update the probe hooks in {} and run pengvin setup mesa",
        mesa.source.display()
    ))
}

/// What the RADV `icd` names was built from, if it is the one setup built.
pub fn identity(settings: &Settings, icd: &Path) -> Option<Identity> {
    let mesa = Mesa::for_driver(settings, Driver::Radv);
    if !same(icd, &mesa.icd) {
        return None;
    }
    mesa.built()?.identity(mesa.driver, PATCH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pengvin_core::paths::Place;

    fn settings_in(temp: &tempfile::TempDir) -> Settings {
        let mut settings = Settings::default();
        settings.paths.deps = Place::new(temp.path().join("deps"));
        settings
    }

    fn write_installed(settings: &Settings, pin: Option<&str>) {
        write_installed_for(settings, Driver::Radv, pin);
    }

    fn write_installed_for(settings: &Settings, driver: Driver, pin: Option<&str>) {
        let (manifest, install) = match driver {
            Driver::Radv => (settings.paths.radv_icd(), settings.paths.radv()),
            Driver::Nvk => (settings.paths.nvk_icd(), settings.paths.nvk()),
        };
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        std::fs::write(&manifest, b"{}").unwrap();
        let built = serde_json::json!({
            "tree": "fixture",
            "pin": pin,
            "options": null,
            "probe_schema": null,
        });
        std::fs::write(install.join(BUILT), serde_json::to_vec(&built).unwrap()).unwrap();
    }

    fn assert_warning(report: &MesaPinReport) {
        let warning = report.warning.as_deref().expect("warning");
        assert!(!warning.is_empty() && warning.len() <= 160);
        assert!(warning.is_ascii());
        assert!(!warning.contains(['/', '\\', '~', '@']));
    }

    #[test]
    fn mesa_pin_status_classifies_match_stale_unknown_and_not_bundled() {
        let expected = expected_pin(Driver::Radv);
        assert!(expected.starts_with(COMMIT));
        assert_eq!(expected.split_whitespace().count(), 2);

        let matching = tempfile::tempdir().unwrap();
        let settings = settings_in(&matching);
        write_installed(&settings, Some(&expected));
        let report = Mesa::radv_pin_report(&settings, true);
        assert_eq!(report.status, MesaPinStatus::Match);
        assert_eq!(report.expected.as_deref(), Some(expected.as_str()));
        assert_eq!(report.built.as_deref(), Some(expected.as_str()));
        assert_eq!(report.warning, None);
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "match");

        let stale = tempfile::tempdir().unwrap();
        let settings = settings_in(&stale);
        let old = format!("{} {}", "0".repeat(40), "1".repeat(64));
        write_installed(&settings, Some(&old));
        let report = Mesa::radv_pin_report(&settings, true);
        assert_eq!(report.status, MesaPinStatus::Stale);
        assert_eq!(report.expected.as_deref(), Some(expected.as_str()));
        assert_eq!(report.built.as_deref(), Some(old.as_str()));
        assert_warning(&report);
        assert!(report.warning.as_deref().is_some_and(|warning| warning.contains("setup mesa")));
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "stale");

        for (case, write) in [
            ("missing marker", false),
            ("empty pin", true),
        ] {
            let unknown = tempfile::tempdir().unwrap();
            let settings = settings_in(&unknown);
            if write {
                write_installed(&settings, None);
            }
            let report = Mesa::radv_pin_report(&settings, true);
            assert_eq!(report.status, MesaPinStatus::Unknown, "case {case}");
            assert_eq!(report.expected.as_deref(), Some(expected.as_str()), "case {case}");
            assert_eq!(report.built, None, "case {case}");
            assert_warning(&report);
            assert!(report.warning.as_deref().is_some_and(|warning| warning.contains("setup mesa")));
            assert_eq!(serde_json::to_value(&report).unwrap()["status"], "unknown");
        }

        let external = tempfile::tempdir().unwrap();
        let settings = settings_in(&external);
        write_installed(&settings, Some(&expected));
        let report = Mesa::radv_pin_report(&settings, false);
        assert_eq!(report.status, MesaPinStatus::NotBundled);
        assert_eq!(report.expected, None, "the bundled pin is not attached to an external driver");
        assert_eq!(report.built, None, "the bundled build pin is not attached to an external driver");
        assert_warning(&report);
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "not-bundled");
    }

    #[test]
    fn mesa_pin_report_is_read_only_and_never_rebuilds() {
        let temp = tempfile::tempdir().unwrap();
        let settings = settings_in(&temp);
        let old = format!("{} {}", "a".repeat(40), "b".repeat(64));
        write_installed(&settings, Some(&old));
        let install = settings.paths.radv();
        let marker = install.join(BUILT);
        let before_marker = std::fs::read(&marker).unwrap();
        let before_entries: Vec<_> = std::fs::read_dir(&install)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        let before_deps: Vec<_> = std::fs::read_dir(&settings.paths.deps)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();

        let stale = Mesa::for_driver(&settings, Driver::Radv).pin_report(true);
        assert_eq!(stale.status, MesaPinStatus::Stale);
        assert!(stale.warning.is_some());
        let external = Mesa::for_driver(&settings, Driver::Radv).pin_report(false);
        assert_eq!(external.status, MesaPinStatus::NotBundled);

        assert_eq!(std::fs::read(&marker).unwrap(), before_marker);
        let after_entries: Vec<_> = std::fs::read_dir(&install)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        let after_deps: Vec<_> = std::fs::read_dir(&settings.paths.deps)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(after_entries, before_entries);
        assert_eq!(after_deps, before_deps);
        assert!(!settings.paths.deps.join("mesa/build").exists());
    }

    #[test]
    fn mesa_pin_report_accepts_legacy_whole_patch_pin() {
        let [expected, legacy] = pins(Driver::Radv, PATCH);
        assert_ne!(expected, legacy, "the per-driver part must differ from the whole patch");
        assert_eq!(expected, expected_pin(Driver::Radv));

        let temp = tempfile::tempdir().unwrap();
        let settings = settings_in(&temp);
        write_installed(&settings, Some(&legacy));
        let report = Mesa::radv_pin_report(&settings, true);
        assert_eq!(report.status, MesaPinStatus::Match);
        assert_eq!(
            report.expected.as_deref(),
            Some(expected.as_str()),
            "expected stays the per-driver pin even for a legacy whole-patch built pin"
        );
        assert_eq!(report.built.as_deref(), Some(legacy.as_str()));
        assert_eq!(report.warning, None);
    }

    #[test]
    fn mesa_pin_report_is_driver_coherent_and_radv_report_forces_radv() {
        let radv_expected = expected_pin(Driver::Radv);
        let nvk_expected = expected_pin(Driver::Nvk);
        assert_ne!(radv_expected, nvk_expected);

        // The generic report on an NVK install classifies against the NVK pin.
        let temp = tempfile::tempdir().unwrap();
        let nvk_settings = settings_in(&temp);
        write_installed_for(&nvk_settings, Driver::Nvk, Some(&nvk_expected));
        let report = Mesa::for_driver(&nvk_settings, Driver::Nvk).pin_report(true);
        assert_eq!(report.status, MesaPinStatus::Match);
        assert_eq!(report.expected.as_deref(), Some(nvk_expected.as_str()));
        assert_eq!(report.built.as_deref(), Some(nvk_expected.as_str()));
        assert_eq!(report.warning, None);

        // Without an NVK marker the warning names NVK, never RADV.
        let missing = tempfile::tempdir().unwrap();
        let settings = settings_in(&missing);
        let report = Mesa::for_driver(&settings, Driver::Nvk).pin_report(true);
        assert_eq!(report.status, MesaPinStatus::Unknown);
        assert_eq!(report.expected.as_deref(), Some(nvk_expected.as_str()));
        assert_eq!(report.built, None);
        assert_warning(&report);
        let warning = report.warning.as_deref().unwrap();
        assert!(warning.contains("bundled NVK"), "warning names NVK: {warning}");
        assert!(!warning.contains("RADV"), "warning must not name RADV: {warning}");

        // The RADV-scoped report forces Driver::Radv: on the settings above,
        // where only a matching NVK is installed, it must not report an NVK
        // match; there is no RADV marker, so it is Unknown with the RADV pin.
        let report = Mesa::radv_pin_report(&nvk_settings, true);
        assert_eq!(report.status, MesaPinStatus::Unknown);
        assert_eq!(report.expected.as_deref(), Some(radv_expected.as_str()));
        assert_eq!(report.built, None);
        assert_warning(&report);
        let warning = report.warning.as_deref().unwrap();
        assert!(warning.contains("bundled RADV"), "warning names RADV: {warning}");
        assert!(!warning.contains("NVK"), "warning must not name NVK: {warning}");

        // A non-RADV active driver (e.g. NVIDIA, where the benchmark caller
        // derives bundled=false) is not-bundled, with neither pin attached.
        let report = Mesa::radv_pin_report(&nvk_settings, false);
        assert_eq!(report.status, MesaPinStatus::NotBundled);
        assert_eq!(report.expected, None);
        assert_eq!(report.built, None);
        assert_warning(&report);
        assert!(
            report.warning.as_deref().is_some_and(|warning| warning.contains("bundled RADV")),
            "not-bundled warning names RADV"
        );
    }
}
