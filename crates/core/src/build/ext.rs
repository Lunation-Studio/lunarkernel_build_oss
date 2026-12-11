// SPDX-License-Identifier: Apache-2.0
//! Extension areas: per-feature storage appended to `task_struct` and
//! `signal_struct`, and kept for each CPU in a per-CPU block of `core/ext`.
//!
//! A feature declares its areas in the `[ext]` section of `manifest.toml`,
//! one inline table per kind:
//!
//! ```toml
//! [ext]
//! task = {
//!   size = 16,
//!   fork = true,
//! }
//! rq = {
//!   size = 64,
//!   align = 64,
//! }
//! ```
//!
//! The build lays out the areas of every planned feature that declares
//! them, sorted by feature ID, and writes the layout twice when `core/ext`
//! is planned: as a C header in the kernel tree ([`HEADER_PATH`]) and as a
//! Rust module in the staged runtime crate, at the path the runtime's
//! provider declares for it; the provider's plugin renders both. Each
//! declaring feature learns which areas are its own from two Kbuild lines
//! ([`kbuild_lines`]).
//!
//! The layout hash identifies a layout: modules built against another
//! layout are refused at load time. It is the first 16 hexadecimal digits
//! of the SHA-256 of the canonical text ([`Layout::canonical`]): one line
//! per declared area, areas in the order task, signal, rq and features by
//! ID within an area, each line `<kind> <feature ID> <offset> <size>
//! <align> <callbacks>` ending in `\n`, where `<callbacks>` is the decimal
//! sum of 1 (fork), 2 (exec), 4 (free) and 8 (owned, task areas only).
//! Without declarations the text is empty.
//!
//! `owned = true` in a task area says that its first word is the pointer of
//! the task's owned value (`task_ext!` with an `owned` field). It is part
//! of the layout identity, so a module that uses the word otherwise is
//! refused at load; a module-mode feature with it must have exactly one
//! module object, and `core/ext` refuses to load that module when it has an
//! exit.

use lunar_plugin_api::generate::{
    ExtArea, ExtFeature, ExtTotal, ExtTotals, GenerateMode, RuntimeRequest,
};
use sha2::{Digest, Sha256};
use toml::{Table, Value};

use crate::config::FeatureMode;

/// The generated C header, relative to the kernel tree.
pub const HEADER_PATH: &str = "include/lunar/ext_layout.h";

/// The largest area a feature may declare, in bytes.
pub const MAX_SIZE: i64 = 256;
/// The largest alignment of an area.
pub const MAX_ALIGN: i64 = 64;
/// The alignment of an area that gives none, and the least alignment of a
/// kind's whole area.
pub const DEFAULT_ALIGN: u64 = 8;

/// The kinds of extension areas, in layout order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Task,
    Signal,
    Rq,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Task, Kind::Signal, Kind::Rq];

    pub fn key(self) -> &'static str {
        match self {
            Kind::Task => "task",
            Kind::Signal => "signal",
            Kind::Rq => "rq",
        }
    }

    /// The callback keys the kind accepts.
    fn callbacks(self) -> &'static [Callback] {
        match self {
            Kind::Task | Kind::Signal => &Callback::ALL,
            Kind::Rq => &[],
        }
    }
}

/// When an area's callback runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Callback {
    Fork,
    Exec,
    Free,
}

impl Callback {
    pub const ALL: [Callback; 3] = [Callback::Fork, Callback::Exec, Callback::Free];

    pub fn key(self) -> &'static str {
        match self {
            Callback::Fork => "fork",
            Callback::Exec => "exec",
            Callback::Free => "free",
        }
    }

    fn bit(self) -> u8 {
        match self {
            Callback::Fork => 1,
            Callback::Exec => 2,
            Callback::Free => 4,
        }
    }
}

/// One declared area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub size: u64,
    pub align: u64,
    pub fork: bool,
    pub exec: bool,
    pub free: bool,
    /// The area starts with the pointer of the task's owned value (task
    /// areas only).
    pub owned: bool,
}

impl Area {
    pub fn has(&self, callback: Callback) -> bool {
        match callback {
            Callback::Fork => self.fork,
            Callback::Exec => self.exec,
            Callback::Free => self.free,
        }
    }

    fn bits(&self) -> u8 {
        Callback::ALL
            .iter()
            .filter(|c| self.has(**c))
            .map(|c| c.bit())
            .sum()
    }

    /// The `<callbacks>` field of the canonical text: the callback bits and
    /// 8 for an owned value.
    fn identity(&self) -> u8 {
        self.bits() + if self.owned { 8 } else { 0 }
    }
}

/// The `[ext]` section of a manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ext {
    pub task: Option<Area>,
    pub signal: Option<Area>,
    pub rq: Option<Area>,
}

impl Ext {
    pub fn area(&self, kind: Kind) -> Option<&Area> {
        match kind {
            Kind::Task => self.task.as_ref(),
            Kind::Signal => self.signal.as_ref(),
            Kind::Rq => self.rq.as_ref(),
        }
    }

    fn area_mut(&mut self, kind: Kind) -> &mut Option<Area> {
        match kind {
            Kind::Task => &mut self.task,
            Kind::Signal => &mut self.signal,
            Kind::Rq => &mut self.rq,
        }
    }

    /// Whether any area has a callback.
    pub fn has_callbacks(&self) -> bool {
        Kind::ALL
            .iter()
            .filter_map(|kind| self.area(*kind))
            .any(|area| area.bits() != 0)
    }

    /// Reads the `[ext]` table. Returns every problem found: unknown keys,
    /// wrong types, sizes outside 1 to 256, alignments that are not a power
    /// of two from 1 to 64, and a section without areas.
    pub fn parse(table: &Table) -> Result<Ext, Vec<String>> {
        let mut ext = Ext::default();
        let mut problems = Vec::new();
        for key in table.keys() {
            if !Kind::ALL.iter().any(|kind| kind.key() == key) {
                problems.push(format!(
                    "[ext] has unknown key {key:?}; the areas are task, signal and rq"
                ));
            }
        }
        for kind in Kind::ALL {
            let Some(value) = table.get(kind.key()) else {
                continue;
            };
            match parse_area(kind, value) {
                Ok(area) => *ext.area_mut(kind) = Some(area),
                Err(mut more) => problems.append(&mut more),
            }
        }
        if table.is_empty() {
            problems.push(
                "[ext] declares no area; declare task, signal or rq, or remove the section"
                    .to_string(),
            );
        }
        if problems.is_empty() {
            Ok(ext)
        } else {
            Err(problems)
        }
    }
}

fn parse_area(kind: Kind, value: &Value) -> Result<Area, Vec<String>> {
    let name = format!("ext.{}", kind.key());
    let Some(table) = value.as_table() else {
        return Err(vec![format!(
            "{name} must be an inline table like {{ size = 8 }}"
        )]);
    };
    let mut problems = Vec::new();
    let takes_owned = kind == Kind::Task;
    for key in table.keys() {
        let known = key == "size"
            || key == "align"
            || (takes_owned && key == "owned")
            || kind.callbacks().iter().any(|c| c.key() == key);
        if !known {
            let allowed = ["size", "align"]
                .into_iter()
                .chain(kind.callbacks().iter().map(|c| c.key()))
                .chain(takes_owned.then_some("owned"))
                .collect::<Vec<_>>()
                .join(", ");
            problems.push(format!(
                "{name} has unknown key {key:?}; it takes {allowed}"
            ));
        }
    }
    let size = match table.get("size") {
        None => {
            problems.push(format!("{name} needs size"));
            0
        }
        Some(Value::Integer(size)) if (1..=MAX_SIZE).contains(size) => *size as u64,
        Some(_) => {
            problems.push(format!(
                "{name}.size must be an integer from 1 to {MAX_SIZE}"
            ));
            0
        }
    };
    let align = match table.get("align") {
        None => DEFAULT_ALIGN,
        Some(Value::Integer(align))
            if (1..=MAX_ALIGN).contains(align) && (*align as u64).is_power_of_two() =>
        {
            *align as u64
        }
        Some(_) => {
            problems.push(format!(
                "{name}.align must be a power of two from 1 to {MAX_ALIGN}"
            ));
            DEFAULT_ALIGN
        }
    };
    let mut flag = |callback: Callback| match table.get(callback.key()) {
        None => false,
        Some(Value::Boolean(value)) => *value,
        Some(_) => {
            if kind.callbacks().contains(&callback) {
                problems.push(format!("{name}.{} must be true or false", callback.key()));
            }
            false
        }
    };
    let (fork, exec, free) = (
        flag(Callback::Fork),
        flag(Callback::Exec),
        flag(Callback::Free),
    );
    let owned = match table.get("owned") {
        Some(Value::Boolean(value)) if takes_owned => *value,
        Some(_) if takes_owned => {
            problems.push(format!("{name}.owned must be true or false"));
            false
        }
        _ => false,
    };
    let area = Area {
        size,
        align,
        fork,
        exec,
        free,
        owned,
    };
    if problems.is_empty() {
        Ok(area)
    } else {
        Err(problems)
    }
}

/// The C name of a feature: its ID with `/`, `-` and `.` replaced by `_`.
pub fn c_name(id: &str) -> String {
    id.replace(['/', '-', '.'], "_")
}

/// The Kbuild lines that tell a declaring feature's C and Rust sources
/// which areas are theirs.
pub fn kbuild_lines(id: &str) -> String {
    let name = c_name(id);
    format!(
        "ccflags-y += -DLUNAR_EXT_SELF={name}\nrustflags-y += --cfg 'lunar_feature=\"{name}\"'\n"
    )
}

/// A planned feature that declares `[ext]`.
#[derive(Debug, Clone)]
pub struct Declarer {
    pub id: String,
    pub mode: FeatureMode,
    pub ext: Ext,
    /// The module objects of a module-mode feature, in declaration order.
    pub modules: Vec<String>,
    /// The Kconfig symbol of the feature's `enable` option, without
    /// `CONFIG_`. Its callbacks are called only while it is set, so that a
    /// planned feature that is configured off leaves no undefined symbol.
    pub enable: Option<String>,
}

/// One area placed in its kind's whole area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub off: u64,
    pub size: u64,
    pub align: u64,
}

#[derive(Debug, Clone)]
pub struct Placed {
    pub id: String,
    pub name: String,
    pub mode: FeatureMode,
    pub modules: Vec<String>,
    pub enable: Option<String>,
    pub ext: Ext,
    pub task: Option<Slot>,
    pub signal: Option<Slot>,
    pub rq: Option<Slot>,
}

impl Placed {
    pub fn slot(&self, kind: Kind) -> Option<Slot> {
        match kind {
            Kind::Task => self.task,
            Kind::Signal => self.signal,
            Kind::Rq => self.rq,
        }
    }

    fn slot_mut(&mut self, kind: Kind) -> &mut Option<Slot> {
        match kind {
            Kind::Task => &mut self.task,
            Kind::Signal => &mut self.signal,
            Kind::Rq => &mut self.rq,
        }
    }
}

/// The size and alignment of a kind's whole area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Total {
    pub size: u64,
    pub align: u64,
}

/// The layout of one build.
#[derive(Debug, Clone)]
pub struct Layout {
    /// Sorted by feature ID.
    pub features: Vec<Placed>,
    /// Task, signal, rq.
    pub totals: [Total; 3],
}

fn align_up(value: u64, align: u64) -> u64 {
    value.div_ceil(align) * align
}

impl Layout {
    /// Lays out the areas of `declarers`. Fails when a module-mode feature
    /// has callbacks (only builtin code can be called from the core kernel)
    /// or an owned task value and more than one module object (each object
    /// zeroes the area when it loads), or two features have the same C name.
    pub fn new(declarers: &[Declarer]) -> Result<Layout, String> {
        let mut sorted: Vec<&Declarer> = declarers.iter().collect();
        sorted.sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
        let mut features: Vec<Placed> = Vec::new();
        for declarer in sorted {
            if declarer.mode == FeatureMode::Module && declarer.ext.has_callbacks() {
                return Err(format!(
                    "feature {} has [ext] callbacks and is planned in module mode; callbacks are only called in builtin features",
                    declarer.id
                ));
            }
            let owned = declarer.ext.task.is_some_and(|area| area.owned);
            if declarer.mode == FeatureMode::Module && owned && declarer.modules.len() != 1 {
                return Err(format!(
                    "feature {} declares an owned task value (ext.task.owned) and has {} module objects in module mode; it needs exactly one, because each object zeroes the area when it loads",
                    declarer.id,
                    declarer.modules.len()
                ));
            }
            let name = c_name(&declarer.id);
            if let Some(other) = features.iter().find(|f| f.name == name) {
                return Err(format!(
                    "features {} and {} both have the C name {name}; rename one of them",
                    other.id, declarer.id
                ));
            }
            features.push(Placed {
                id: declarer.id.clone(),
                name,
                mode: declarer.mode,
                modules: declarer.modules.clone(),
                enable: declarer.enable.clone(),
                ext: declarer.ext.clone(),
                task: None,
                signal: None,
                rq: None,
            });
        }
        let mut totals = [Total {
            size: 0,
            align: DEFAULT_ALIGN,
        }; 3];
        for (index, kind) in Kind::ALL.into_iter().enumerate() {
            let mut off = 0;
            let mut align = DEFAULT_ALIGN;
            for feature in &mut features {
                let Some(area) = feature.ext.area(kind).copied() else {
                    continue;
                };
                off = align_up(off, area.align);
                *feature.slot_mut(kind) = Some(Slot {
                    off,
                    size: area.size,
                    align: area.align,
                });
                off += area.size;
                align = align.max(area.align);
            }
            totals[index] = Total {
                size: align_up(off, align),
                align,
            };
        }
        Ok(Layout { features, totals })
    }

    pub fn total(&self, kind: Kind) -> Total {
        self.totals[Kind::ALL.iter().position(|k| *k == kind).unwrap()]
    }

    /// The canonical text the hash is computed from (see the module
    /// documentation).
    pub fn canonical(&self) -> String {
        let mut text = String::new();
        for kind in Kind::ALL {
            for feature in &self.features {
                if let (Some(slot), Some(area)) = (feature.slot(kind), feature.ext.area(kind)) {
                    text.push_str(&format!(
                        "{} {} {} {} {} {}\n",
                        kind.key(),
                        feature.id,
                        slot.off,
                        slot.size,
                        slot.align,
                        area.identity()
                    ));
                }
            }
        }
        text
    }

    /// The first 16 hexadecimal digits of the canonical text's SHA-256.
    pub fn hash(&self) -> String {
        let digest = Sha256::digest(self.canonical().as_bytes());
        crate::source::content::hex(&digest[..8])
    }

    /// What lunar asks the provider's plugin to render the layout files
    /// from: the placed layout, its hash, and whether the runtime provider
    /// is a builtin feature of this build (only then is the layout's Rust
    /// module staged).
    pub fn request(&self, provider_builtin: bool) -> RuntimeRequest {
        let total = |kind| {
            let total = self.total(kind);
            ExtTotal {
                size: total.size,
                align: total.align,
            }
        };
        let area = |feature: &Placed, kind| {
            let (slot, area) = (feature.slot(kind)?, feature.ext.area(kind)?);
            Some(ExtArea {
                off: slot.off,
                size: slot.size,
                align: slot.align,
                fork: area.fork,
                exec: area.exec,
                free: area.free,
                owned: area.owned,
            })
        };
        RuntimeRequest {
            hash: self.hash(),
            totals: ExtTotals {
                task: total(Kind::Task),
                signal: total(Kind::Signal),
                rq: total(Kind::Rq),
            },
            features: self
                .features
                .iter()
                .map(|feature| ExtFeature {
                    id: feature.id.clone(),
                    c_name: feature.name.clone(),
                    mode: match feature.mode {
                        FeatureMode::Builtin => GenerateMode::Builtin,
                        FeatureMode::Module => GenerateMode::Module,
                    },
                    modules: feature.modules.clone(),
                    enable: feature.enable.clone(),
                    task: area(feature, Kind::Task),
                    signal: area(feature, Kind::Signal),
                    rq: area(feature, Kind::Rq),
                })
                .collect(),
            provider_builtin,
        }
    }
}

#[cfg(test)]
mod tests {
    use lunar_plugin_api::generate::{GenerateRequest, RuntimeFiles};

    use super::*;

    /// The layout files that the recorded plugin renders for `layout`; the
    /// Rust module only with a builtin provider of the runtime.
    fn files(layout: &Layout, provider_builtin: bool) -> RuntimeFiles {
        let found = crate::build::generate_recorded::answer(
            GenerateMode::Builtin,
            GenerateRequest::Runtime(layout.request(provider_builtin)),
        );
        assert!(found.files.is_empty() && found.append.is_empty() && found.members.is_empty());
        let files = found.runtime.expect("the runtime unit has its files");
        assert_eq!(files.ext_layout_rs.is_some(), provider_builtin);
        files
    }

    fn area(size: u64, align: u64, callbacks: &[Callback]) -> Area {
        Area {
            size,
            align,
            fork: callbacks.contains(&Callback::Fork),
            exec: callbacks.contains(&Callback::Exec),
            free: callbacks.contains(&Callback::Free),
            owned: false,
        }
    }

    fn declarer(id: &str, mode: FeatureMode, ext: Ext, modules: &[&str]) -> Declarer {
        Declarer {
            id: id.to_string(),
            mode,
            ext,
            modules: modules.iter().map(ToString::to_string).collect(),
            enable: Some(c_name(id).to_ascii_uppercase()),
        }
    }

    /// The example of the format: a builtin feature with all three areas
    /// and a module feature with a task area, listed out of order.
    fn example() -> Layout {
        Layout::new(&[
            declarer(
                "tests/core/ext_module",
                FeatureMode::Module,
                Ext {
                    task: Some(area(8, 8, &[])),
                    ..Ext::default()
                },
                &["lunar_ext_module"],
            ),
            declarer(
                "tests/core/ext_builtin",
                FeatureMode::Builtin,
                Ext {
                    task: Some(area(16, 8, &[Callback::Fork, Callback::Free])),
                    signal: Some(area(8, 8, &[Callback::Exec])),
                    rq: Some(area(8, 8, &[])),
                },
                &[],
            ),
        ])
        .unwrap()
    }

    const EXAMPLE_HEADER: &str = r#"/* SPDX-License-Identifier: GPL-2.0 */
/* @generated by lunar. Do not edit; run "lunar build" to regenerate. */
#ifndef _LUNAR_EXT_LAYOUT_H
#define _LUNAR_EXT_LAYOUT_H

#define LUNAR_EXT_HASH "@HASH@"

#define LUNAR_EXT_TASK_SIZE 24
#define LUNAR_EXT_TASK_ALIGN 8
#define LUNAR_EXT_SIGNAL_SIZE 8
#define LUNAR_EXT_SIGNAL_ALIGN 8
#define LUNAR_EXT_RQ_SIZE 8
#define LUNAR_EXT_RQ_ALIGN 8

#define LUNAR_EXT_TASK_OFF_tests_core_ext_builtin 0
#define LUNAR_EXT_TASK_SIZE_tests_core_ext_builtin 16
#define LUNAR_EXT_TASK_ALIGN_tests_core_ext_builtin 8
#define LUNAR_EXT_SIGNAL_OFF_tests_core_ext_builtin 0
#define LUNAR_EXT_SIGNAL_SIZE_tests_core_ext_builtin 8
#define LUNAR_EXT_SIGNAL_ALIGN_tests_core_ext_builtin 8
#define LUNAR_EXT_RQ_OFF_tests_core_ext_builtin 0
#define LUNAR_EXT_RQ_SIZE_tests_core_ext_builtin 8
#define LUNAR_EXT_RQ_ALIGN_tests_core_ext_builtin 8
#define LUNAR_EXT_TASK_OFF_tests_core_ext_module 16
#define LUNAR_EXT_TASK_SIZE_tests_core_ext_module 8
#define LUNAR_EXT_TASK_ALIGN_tests_core_ext_module 8

struct task_struct;
struct signal_struct;

void lunar_ext_tests_core_ext_builtin_task_fork(struct task_struct *child, struct task_struct *parent, u64 clone_flags);
void lunar_ext_tests_core_ext_builtin_task_free(struct task_struct *task);
void lunar_ext_tests_core_ext_builtin_signal_exec(struct signal_struct *sig);

#define LUNAR_EXT_TASK_FORK_CALLS(child, parent, flags) do { if (IS_ENABLED(CONFIG_TESTS_CORE_EXT_BUILTIN)) lunar_ext_tests_core_ext_builtin_task_fork(child, parent, flags); } while (0)
#define LUNAR_EXT_TASK_EXEC_CALLS(task) do { } while (0)
#define LUNAR_EXT_TASK_FREE_CALLS(task) do { if (IS_ENABLED(CONFIG_TESTS_CORE_EXT_BUILTIN)) lunar_ext_tests_core_ext_builtin_task_free(task); } while (0)
#define LUNAR_EXT_SIGNAL_FORK_CALLS(sig, parent, flags) do { } while (0)
#define LUNAR_EXT_SIGNAL_EXEC_CALLS(sig) do { if (IS_ENABLED(CONFIG_TESTS_CORE_EXT_BUILTIN)) lunar_ext_tests_core_ext_builtin_signal_exec(sig); } while (0)
#define LUNAR_EXT_SIGNAL_FREE_CALLS(sig) do { } while (0)

/* X(module name, task off, task size, signal off, signal size, rq off, rq size, owned) */
#define LUNAR_EXT_MODULES(X) \
	X("lunar_ext_module", 16, 8, 0, 0, 0, 0, 0)

#endif /* _LUNAR_EXT_LAYOUT_H */
"#;

    const EXAMPLE_RUST: &str = r#"// SPDX-License-Identifier: GPL-2.0
// @generated by lunar. Do not edit; run "lunar build" to regenerate.

//! Extension area layout of this build.

pub const HASH: &str = "@HASH@";
pub const MODINFO: [u8; 27] = *b"lunar_ext=@HASH@\0";
pub const TASK_SIZE: usize = 24;
pub const TASK_ALIGN: usize = 8;
pub const SIGNAL_SIZE: usize = 8;
pub const SIGNAL_ALIGN: usize = 8;
pub const RQ_SIZE: usize = 8;
pub const RQ_ALIGN: usize = 8;

pub mod tests_core_ext_builtin {
    use crate::ext::Slot;

    pub const TASK: Option<Slot> = Some(Slot::new(0, 16, 8));
    pub const SIGNAL: Option<Slot> = Some(Slot::new(0, 8, 8));
    pub const RQ: Option<Slot> = Some(Slot::new(0, 8, 8));
    pub const TASK_OWNED: bool = false;
}

pub mod tests_core_ext_module {
    use crate::ext::Slot;

    pub const TASK: Option<Slot> = Some(Slot::new(16, 8, 8));
    pub const SIGNAL: Option<Slot> = None;
    pub const RQ: Option<Slot> = None;
    pub const TASK_OWNED: bool = false;
}

#[doc(hidden)]
#[macro_export]
macro_rules! __lunar_ext_self {
    ($cb:ident $(, $args:tt)*) => {
        #[cfg(lunar_feature = "tests_core_ext_builtin")]
        $crate::$cb!(tests_core_ext_builtin $(, $args)*);
        #[cfg(lunar_feature = "tests_core_ext_module")]
        $crate::$cb!(tests_core_ext_module $(, $args)*);
        #[cfg(not(any(lunar_feature = "tests_core_ext_builtin", lunar_feature = "tests_core_ext_module")))]
        ::core::compile_error!("this feature declares no [ext] in its manifest.toml");
    };
}
"#;

    const EMPTY_HEADER: &str = r#"/* SPDX-License-Identifier: GPL-2.0 */
/* @generated by lunar. Do not edit; run "lunar build" to regenerate. */
#ifndef _LUNAR_EXT_LAYOUT_H
#define _LUNAR_EXT_LAYOUT_H

#define LUNAR_EXT_HASH "e3b0c44298fc1c14"

#define LUNAR_EXT_TASK_SIZE 0
#define LUNAR_EXT_TASK_ALIGN 8
#define LUNAR_EXT_SIGNAL_SIZE 0
#define LUNAR_EXT_SIGNAL_ALIGN 8
#define LUNAR_EXT_RQ_SIZE 0
#define LUNAR_EXT_RQ_ALIGN 8

struct task_struct;
struct signal_struct;

#define LUNAR_EXT_TASK_FORK_CALLS(child, parent, flags) do { } while (0)
#define LUNAR_EXT_TASK_EXEC_CALLS(task) do { } while (0)
#define LUNAR_EXT_TASK_FREE_CALLS(task) do { } while (0)
#define LUNAR_EXT_SIGNAL_FORK_CALLS(sig, parent, flags) do { } while (0)
#define LUNAR_EXT_SIGNAL_EXEC_CALLS(sig) do { } while (0)
#define LUNAR_EXT_SIGNAL_FREE_CALLS(sig) do { } while (0)

/* X(module name, task off, task size, signal off, signal size, rq off, rq size, owned) */
#define LUNAR_EXT_MODULES(X)

#endif /* _LUNAR_EXT_LAYOUT_H */
"#;

    const EMPTY_RUST: &str = r#"// SPDX-License-Identifier: GPL-2.0
// @generated by lunar. Do not edit; run "lunar build" to regenerate.

//! Extension area layout of this build.

pub const HASH: &str = "e3b0c44298fc1c14";
pub const MODINFO: [u8; 27] = *b"lunar_ext=e3b0c44298fc1c14\0";
pub const TASK_SIZE: usize = 0;
pub const TASK_ALIGN: usize = 8;
pub const SIGNAL_SIZE: usize = 0;
pub const SIGNAL_ALIGN: usize = 8;
pub const RQ_SIZE: usize = 0;
pub const RQ_ALIGN: usize = 8;

#[doc(hidden)]
#[macro_export]
macro_rules! __lunar_ext_self {
    ($cb:ident $(, $args:tt)*) => {
        #[cfg(not(any()))]
        ::core::compile_error!("this feature declares no [ext] in its manifest.toml");
    };
}
"#;

    #[test]
    fn example_files_match_the_format() {
        let layout = example();
        let hash = layout.hash();
        let files = files(&layout, true);
        assert_eq!(files.ext_layout_h, EXAMPLE_HEADER.replace("@HASH@", &hash));
        assert_eq!(
            files.ext_layout_rs.unwrap(),
            EXAMPLE_RUST.replace("@HASH@", &hash)
        );
    }

    #[test]
    fn empty_layout_still_has_both_files() {
        let layout = Layout::new(&[]).unwrap();
        assert_eq!(layout.canonical(), "");
        let files = files(&layout, true);
        assert_eq!(files.ext_layout_h, EMPTY_HEADER);
        assert_eq!(files.ext_layout_rs.unwrap(), EMPTY_RUST);
    }

    #[test]
    fn hash_is_stable_and_follows_the_canonical_text() {
        let layout = example();
        assert_eq!(
            layout.canonical(),
            "task tests/core/ext_builtin 0 16 8 5\ntask tests/core/ext_module 16 8 8 0\nsignal tests/core/ext_builtin 0 8 8 2\nrq tests/core/ext_builtin 0 8 8 0\n"
        );
        assert_eq!(layout.hash(), "a0567548012e06ae");
        // Mode and module names are not part of the layout.
        let mut moved = example();
        moved.features[1].mode = FeatureMode::Builtin;
        moved.features[1].modules.clear();
        assert_eq!(moved.hash(), layout.hash());
        // A callback is.
        let mut changed = example();
        changed.features[0].ext.task.as_mut().unwrap().exec = true;
        assert_ne!(changed.hash(), layout.hash());
        // So is an owned task value.
        let mut owned = example();
        owned.features[1].ext.task.as_mut().unwrap().owned = true;
        assert!(
            owned
                .canonical()
                .contains("task tests/core/ext_module 16 8 8 8\n")
        );
        assert_ne!(owned.hash(), layout.hash());
    }

    #[test]
    fn an_owned_task_value_is_recorded_and_needs_one_module_object() {
        let mut task = area(8, 8, &[]);
        task.owned = true;
        let ext = Ext {
            task: Some(task),
            ..Ext::default()
        };
        let layout =
            Layout::new(&[declarer("m", FeatureMode::Module, ext.clone(), &["m_one"])]).unwrap();
        let files = files(&layout, true);
        assert!(
            files
                .ext_layout_h
                .contains("X(\"m_one\", 0, 8, 0, 0, 0, 0, 1)")
        );
        assert!(
            files
                .ext_layout_rs
                .unwrap()
                .contains("    pub const TASK_OWNED: bool = true;\n")
        );
        let error = Layout::new(&[declarer(
            "m",
            FeatureMode::Module,
            ext.clone(),
            &["m_one", "m_two"],
        )])
        .unwrap_err();
        assert!(error.contains("exactly one"), "{error}");
        // Builtin areas are never zeroed, so their objects do not matter.
        Layout::new(&[declarer("m", FeatureMode::Builtin, ext, &[])]).unwrap();
    }

    #[test]
    fn owned_is_a_key_of_task_areas_only() {
        let parse = |text: &str| Ext::parse(&text.parse::<Table>().unwrap());
        assert!(
            parse("task = { size = 8, owned = true }")
                .unwrap()
                .task
                .unwrap()
                .owned
        );
        let problems = parse("signal = { size = 8, owned = true }").unwrap_err();
        assert!(
            problems[0].contains("unknown key \"owned\""),
            "{problems:?}"
        );
        let problems = parse("task = { size = 8, owned = 1 }").unwrap_err();
        assert!(
            problems[0].contains("owned must be true or false"),
            "{problems:?}"
        );
    }

    #[test]
    fn areas_are_aligned_in_id_order() {
        let layout = Layout::new(&[
            declarer(
                "b",
                FeatureMode::Builtin,
                Ext {
                    task: Some(area(64, 64, &[])),
                    rq: Some(area(1, 1, &[])),
                    ..Ext::default()
                },
                &[],
            ),
            declarer(
                "a/x",
                FeatureMode::Builtin,
                Ext {
                    task: Some(area(3, 1, &[])),
                    rq: Some(area(2, 2, &[])),
                    signal: Some(area(5, 4, &[])),
                },
                &[],
            ),
            declarer(
                "c-d.e",
                FeatureMode::Builtin,
                Ext {
                    task: Some(area(4, 4, &[])),
                    rq: Some(area(4, 4, &[])),
                    ..Ext::default()
                },
                &[],
            ),
        ])
        .unwrap();
        let names: Vec<&str> = layout.features.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a_x", "b", "c_d_e"]);
        let offsets = |kind| {
            layout
                .features
                .iter()
                .map(|f| f.slot(kind).map(|s| s.off))
                .collect::<Vec<_>>()
        };
        assert_eq!(offsets(Kind::Task), [Some(0), Some(64), Some(128)]);
        assert_eq!(offsets(Kind::Signal), [Some(0), None, None]);
        assert_eq!(offsets(Kind::Rq), [Some(0), Some(2), Some(4)]);
        // Whole areas: the largest alignment, at least 8, and a size
        // rounded up to it.
        assert_eq!(
            layout.total(Kind::Task),
            Total {
                size: 192,
                align: 64
            }
        );
        assert_eq!(layout.total(Kind::Signal), Total { size: 8, align: 8 });
        assert_eq!(layout.total(Kind::Rq), Total { size: 8, align: 8 });
    }

    #[test]
    fn module_callbacks_and_equal_c_names_are_refused() {
        let with_fork = Ext {
            task: Some(area(8, 8, &[Callback::Fork])),
            ..Ext::default()
        };
        let err = Layout::new(&[declarer(
            "m",
            FeatureMode::Module,
            with_fork.clone(),
            &["m"],
        )])
        .unwrap_err();
        assert!(err.contains("module mode"), "{err}");
        let err = Layout::new(&[
            declarer("a/b_c", FeatureMode::Builtin, with_fork.clone(), &[]),
            declarer("a_b/c", FeatureMode::Builtin, with_fork, &[]),
        ])
        .unwrap_err();
        assert!(err.contains("both have the C name a_b_c"), "{err}");
    }

    fn parse(text: &str) -> Result<Ext, Vec<String>> {
        let table: Table = toml::from_str(text).unwrap();
        Ext::parse(table["ext"].as_table().unwrap())
    }

    #[test]
    fn parse_reads_inline_tables_with_defaults() {
        let ext = parse(
            "[ext]\ntask = {\n  size = 8,\n  fork = true,\n}\nsignal = { size = 16, align = 16, exec = true }\nrq = { size = 64, align = 64 }\n",
        )
        .unwrap();
        assert_eq!(ext.task, Some(area(8, 8, &[Callback::Fork])));
        assert_eq!(ext.signal, Some(area(16, 16, &[Callback::Exec])));
        assert_eq!(ext.rq, Some(area(64, 64, &[])));
        assert!(ext.has_callbacks());
    }

    #[test]
    fn parse_reports_every_problem() {
        let cases = [
            ("[ext]\n", "declares no area"),
            ("[ext]\nmm = { size = 8 }\n", "unknown key \"mm\""),
            ("[ext]\ntask = 8\n", "ext.task must be an inline table"),
            ("[ext]\ntask = { align = 8 }\n", "ext.task needs size"),
            (
                "[ext]\ntask = { size = 0 }\n",
                "ext.task.size must be an integer from 1 to 256",
            ),
            ("[ext]\ntask = { size = 257 }\n", "from 1 to 256"),
            ("[ext]\ntask = { size = \"8\" }\n", "from 1 to 256"),
            ("[ext]\ntask = { size = 8, align = 3 }\n", "power of two"),
            ("[ext]\ntask = { size = 8, align = 128 }\n", "power of two"),
            ("[ext]\ntask = { size = 8, align = 0 }\n", "power of two"),
            (
                "[ext]\ntask = { size = 8, fork = 1 }\n",
                "ext.task.fork must be true or false",
            ),
            (
                "[ext]\ntask = { size = 8, clone = true }\n",
                "unknown key \"clone\"",
            ),
            (
                "[ext]\nrq = { size = 8, fork = true }\n",
                "ext.rq has unknown key \"fork\"; it takes size, align",
            ),
        ];
        for (text, needle) in cases {
            let problems = parse(text).unwrap_err();
            assert!(
                problems.iter().any(|p| p.contains(needle)),
                "{text:?}: {problems:?}"
            );
        }
    }

    #[test]
    fn kbuild_lines_name_the_feature() {
        assert_eq!(
            kbuild_lines("tests/core/ext_builtin"),
            "ccflags-y += -DLUNAR_EXT_SELF=tests_core_ext_builtin\nrustflags-y += --cfg 'lunar_feature=\"tests_core_ext_builtin\"'\n"
        );
    }

    #[test]
    fn without_a_builtin_provider_only_the_header_is_rendered() {
        let mut task = area(8, 8, &[]);
        task.owned = true;
        let owned = Layout::new(&[
            declarer(
                "m",
                FeatureMode::Module,
                Ext {
                    task: Some(task),
                    ..Ext::default()
                },
                &["m_one"],
            ),
            declarer(
                "b",
                FeatureMode::Builtin,
                Ext {
                    task: Some(area(64, 64, &[Callback::Exec])),
                    signal: Some(area(4, 4, &[Callback::Fork, Callback::Free])),
                    ..Ext::default()
                },
                &[],
            ),
        ])
        .unwrap();
        let files = files(&owned, false);
        assert!(files.ext_layout_h.contains(&owned.hash()));
        assert!(files.ext_layout_h.contains("X(\"m_one\", "));
    }
}
