// SPDX-License-Identifier: Apache-2.0
//! Generating the kernel-side files of a v2 feature: its `Kconfig` (from
//! `config.toml`), its `Kbuild` (from `build.toml`, builtin and module
//! form), the config fragment lines (from `[preset]`), the module form's
//! `make` arguments, with `[general] generate_modinfo`, the modinfo block
//! appended to each object's `modinfo_into` source and, with
//! `[rust.bindgen]`, the staged `ffi_bindings.rs` that includes the bindgen
//! output, in the FFI boundary of the bindgen header.
//!
//! The input is expected to have passed `manifest::check`; a reference that
//! does not resolve is still an error here rather than a wrong file.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::infra::generated::BUILD_MARKER;
use toml::Value;

use crate::build::facts::FeatureFacts;
use crate::build::feature::{LUNAR_DIR, tree_dir};
use crate::build::manifest::manifest::{Manifest, OriginKind, module_license};
use crate::build::manifest::objects::{
    BuildSpec, FFI_BINDINGS, FFI_BINDINGS_OUTPUT, Object, ObjectGlueExt, RUST_ROOT, branch_version,
    contributed_root, stem,
};
use crate::build::manifest::options::{
    ConfigOption, Depends, OptionType, Options, Reference, Select, parse_default, parse_reference,
};

pub const KCONFIG_FILE: &str = "Kconfig";
pub const KBUILD_FILE: &str = "Kbuild";
const SPDX_LINE: &str = "# SPDX-License-Identifier: GPL-2.0";
/// The subdirectory of a host's staged directory that holds the files of
/// the features contributing to it.
pub const CONTRIB_DIR: &str = "contrib";

/// Where the files of contributing feature `id` are staged, relative to
/// the host's staged directory.
pub fn contrib_dir(id: &str) -> String {
    format!("{CONTRIB_DIR}/{id}")
}

fn has_optional_guard(expression: &str, symbol: &str) -> bool {
    let mut expression = expression.trim();
    while expression.starts_with('(') && expression.ends_with(')') {
        let mut depth = 0;
        let outer = expression.char_indices().all(|(i, c)| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            depth != 0 || i == expression.len() - 1
        });
        if !outer {
            break;
        }
        expression = expression[1..expression.len() - 1].trim();
    }
    let compact: String = expression.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == format!("{symbol}||!{symbol}") {
        return true;
    }
    let mut depth = 0;
    let mut start = 0;
    let mut terms = Vec::new();
    for (i, c) in expression.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            '|' if depth == 0 => return false,
            '&' if depth == 0 && expression[i..].starts_with("&&") => {
                terms.push(&expression[start..i]);
                start = i + 2;
            }
            _ => {}
        }
    }
    if terms.is_empty() {
        return false;
    }
    terms.push(&expression[start..]);
    terms
        .into_iter()
        .any(|term| has_optional_guard(term, symbol))
}

/// A parsed v2 feature ready to be rendered.
#[derive(Debug, Clone, PartialEq)]
pub struct V2Feature {
    pub id: String,
    pub manifest: Manifest,
    pub options: Options,
    pub build: BuildSpec,
    /// The `id` of the feature's vendor: who wrote original code, in the
    /// modinfo block.
    pub vendor: String,
    /// `[general] generate_modinfo` of `lunar.toml`.
    pub generate_modinfo: bool,
    /// The selected features that contribute to this one, in plan order; their
    /// `contribute` entries are rendered into this feature's Kbuild. Filled
    /// when the host is staged or rendered, empty otherwise.
    pub contributors: Vec<Arc<V2Feature>>,
    /// The source facts of the tree it was read from, for the generators
    /// and the gates that read its sources.
    pub facts: Arc<FeatureFacts>,
}

/// Quotes a Kconfig string: `\` and `"` are escaped.
pub fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The `help` block of a description: each line indented by a tab and two
/// spaces, empty lines kept empty, leading and trailing empty lines dropped.
pub fn help_block(description: &str) -> String {
    let lines: Vec<&str> = description.lines().collect();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    let Some(first) = first else {
        return String::new();
    };
    let last = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .unwrap_or(first);
    let mut text = String::from("\thelp\n");
    for line in &lines[first..=last] {
        let line = line.trim_end();
        if line.is_empty() {
            text.push('\n');
        } else {
            text.push_str(&format!("\t  {line}\n"));
        }
    }
    text
}

impl V2Feature {
    /// The feature this one contributes sources to ([`BuildSpec::host`]).
    pub fn host(&self) -> Option<&str> {
        self.build.host()
    }

    /// The stock modules the feature replaces, `replaces = true` resolved to
    /// the objects it builds.
    pub fn replaced_modules(&self) -> Vec<String> {
        self.manifest.stock.replaced(self.build.object_names())
    }

    /// Adds hard requirements to the enable option's handwritten depends.
    /// Existing positive conjuncts are retained once; an OR or negation does
    /// not satisfy a hard dependency. Peers and ordering never enter Kconfig.
    pub fn add_requires_depends(&mut self, symbols: &[String]) {
        let Some(enable) = self.options.list.iter_mut().find(|o| o.key == "enable") else {
            return;
        };
        for symbol in symbols {
            let depends = enable.spec.depends.get_or_insert_with(Depends::default);
            let positive = |term: &str| {
                let term = term.trim().trim_matches(['(', ')']).trim();
                term == symbol || term == format!("{symbol}=y")
            };
            let present = depends.all.iter().any(|term| positive(term))
                || depends.expr.as_ref().is_some_and(|expr| {
                    !expr.contains(['|', '!', '"']) && expr.split("&&").any(positive)
                });
            if !present {
                depends.all.push(symbol.clone());
            }
        }
    }

    /// Adds `select` targets to the enable option. A symbol that a
    /// handwritten `select.force` entry already names, as the symbol or as
    /// one of this feature's keys, is not added again.
    pub fn add_selects(&mut self, symbols: &[String]) {
        let Some(index) = self.options.list.iter().position(|o| o.key == "enable") else {
            return;
        };
        let mut present: Vec<String> = self.options.list[index]
            .spec
            .select
            .iter()
            .flat_map(|s| &s.force)
            .filter_map(|target| match parse_reference(target) {
                Some(Reference::Symbol(symbol, None)) => Some(symbol.to_string()),
                Some(Reference::Key(key, None)) => self.options.get(key).map(|o| o.symbol.clone()),
                _ => None,
            })
            .collect();
        let enable = &mut self.options.list[index];
        for symbol in symbols {
            if !present.contains(symbol) {
                enable
                    .spec
                    .select
                    .get_or_insert_with(Select::default)
                    .force
                    .push(symbol.clone());
                present.push(symbol.clone());
            }
        }
    }

    /// The symbols that the enable option's `select.force` names.
    pub fn enable_selects(&self) -> Vec<String> {
        let Some(enable) = self.options.get("enable") else {
            return Vec::new();
        };
        enable
            .spec
            .select
            .iter()
            .flat_map(|s| &s.force)
            .filter_map(|target| self.resolve(target).ok())
            .filter_map(|(symbol, value)| value.is_none().then_some(symbol))
            .collect()
    }

    /// Adds tristate mode guards for optional providers to the enable option.
    /// Existing guards in either structured or raw conjunctions are kept once.
    pub fn add_optional_depends(&mut self, symbols: &[String]) {
        let Some(enable) = self.options.list.iter_mut().find(|o| o.key == "enable") else {
            return;
        };
        let depends = enable.spec.depends.get_or_insert_with(Depends::default);
        let mut guards = Vec::new();
        for symbol in symbols {
            let guard = format!("({symbol} || !{symbol})");
            let present = depends
                .all
                .iter()
                .any(|term| has_optional_guard(term, symbol))
                || depends
                    .expr
                    .as_ref()
                    .is_some_and(|expr| has_optional_guard(expr, symbol));
            if !present && !guards.contains(&guard) {
                guards.push(guard);
            }
        }
        if !guards.is_empty() {
            let guards = guards.join(" && ");
            depends.expr = Some(match depends.expr.take() {
                Some(expr) => format!("({expr}) && {guards}"),
                None => guards,
            });
        }
    }

    fn option(&self, key: &str) -> Result<&ConfigOption, String> {
        self.options
            .get(key)
            .ok_or_else(|| format!("{key} is not a key of config.toml"))
    }

    /// The Kconfig symbol of `key`, which must not be an enum.
    fn key_symbol(&self, key: &str) -> Result<&str, String> {
        let option = self.option(key)?;
        if option.spec.kind == OptionType::Enum {
            return Err(format!(
                "{key} is an enum; name one of its values ({key}=<value>)"
            ));
        }
        Ok(&option.symbol)
    }

    /// One element as `(symbol, value)`: `key=value` of an enum becomes the
    /// member symbol without a value, a string value is quoted.
    fn resolve(&self, element: &str) -> Result<(String, Option<String>), String> {
        match parse_reference(element) {
            Some(Reference::Symbol(symbol, value)) => {
                Ok((symbol.to_string(), value.map(str::to_string)))
            }
            Some(Reference::Key(key, None)) => Ok((self.key_symbol(key)?.to_string(), None)),
            Some(Reference::Key(key, Some(value))) => {
                let option = self.option(key)?;
                match option.spec.kind {
                    OptionType::Enum => {
                        let member = option
                            .value(value)
                            .ok_or_else(|| format!("{value} is not a value of enum {key}"))?;
                        Ok((member.symbol.clone(), None))
                    }
                    OptionType::String => Ok((option.symbol.clone(), Some(quote(value)))),
                    _ => Ok((option.symbol.clone(), Some(value.to_string()))),
                }
            }
            None => Err(format!("{element:?} is not a key, a symbol or X=value")),
        }
    }

    fn positive(&self, element: &str) -> Result<String, String> {
        Ok(match self.resolve(element)? {
            (symbol, None) => symbol,
            (symbol, Some(value)) => format!("{symbol}={value}"),
        })
    }

    fn negative(&self, element: &str) -> Result<String, String> {
        Ok(match self.resolve(element)? {
            (symbol, None) => format!("!{symbol}"),
            (symbol, Some(value)) => format!("{symbol} != {value}"),
        })
    }

    fn join(
        &self,
        elements: &[String],
        f: fn(&Self, &str) -> Result<String, String>,
        op: &str,
    ) -> Result<String, String> {
        Ok(elements
            .iter()
            .map(|e| f(self, e))
            .collect::<Result<Vec<_>, _>>()?
            .join(op))
    }

    /// The groups of a `depends` table as expressions, in the order all,
    /// any, not, expr, each with whether it is an `||` (or raw) group.
    fn groups(&self, depends: &Depends) -> Result<Vec<(String, bool)>, String> {
        let mut groups = Vec::new();
        if !depends.all.is_empty() {
            groups.push((self.join(&depends.all, Self::positive, " && ")?, false));
        }
        if !depends.any.is_empty() {
            groups.push((self.join(&depends.any, Self::positive, " || ")?, true));
        }
        if !depends.not.is_empty() {
            groups.push((self.join(&depends.not, Self::negative, " && ")?, false));
        }
        if let Some(expr) = &depends.expr {
            groups.push((expr.trim().to_string(), true));
        }
        Ok(groups)
    }

    fn depends_lines(&self, depends: Option<&Depends>) -> Result<String, String> {
        let Some(depends) = depends else {
            return Ok(String::new());
        };
        Ok(self
            .groups(depends)?
            .into_iter()
            .map(|(expr, _)| format!("\tdepends on {expr}\n"))
            .collect())
    }

    /// The `if` of a default as one expression: the groups joined by `&&`,
    /// an `any` or `expr` group in parentheses when there are several.
    pub fn condition(&self, depends: &Depends) -> Result<String, String> {
        let groups = self.groups(depends)?;
        if groups.len() == 1 {
            return Ok(groups.into_iter().next().unwrap().0);
        }
        Ok(groups
            .into_iter()
            .map(|(expr, wrap)| if wrap { format!("({expr})") } else { expr })
            .collect::<Vec<_>>()
            .join(" && "))
    }

    fn default_value(&self, option: &ConfigOption, value: &Value) -> Result<String, String> {
        let bad = || format!("default {value} does not fit option {}", option.key);
        Ok(match (option.spec.kind, value) {
            (OptionType::Bool, Value::Boolean(b)) => if *b { "y" } else { "n" }.to_string(),
            (OptionType::Tristate, Value::Boolean(b)) => if *b { "y" } else { "n" }.to_string(),
            (OptionType::Tristate, Value::String(s)) => s.clone(),
            (OptionType::String, Value::String(s)) => quote(s),
            (OptionType::Int, Value::Integer(n)) => n.to_string(),
            (OptionType::Hex, Value::String(s)) => s.clone(),
            (OptionType::Enum, Value::String(s)) => option.value(s).ok_or_else(bad)?.symbol.clone(),
            _ => return Err(bad()),
        })
    }

    fn default_lines(&self, option: &ConfigOption) -> Result<String, String> {
        let Some(default) = &option.spec.default else {
            return Ok(String::new());
        };
        let mut text = String::new();
        for item in parse_default(default)? {
            let value = self.default_value(option, &item.value)?;
            match &item.condition {
                Some(condition) => text.push_str(&format!(
                    "\tdefault {value} if {}\n",
                    self.condition(condition)?
                )),
                None => text.push_str(&format!("\tdefault {value}\n")),
            }
        }
        Ok(text)
    }

    fn select_lines(&self, option: &ConfigOption) -> Result<String, String> {
        let Some(select) = &option.spec.select else {
            return Ok(String::new());
        };
        let mut text = String::new();
        for (word, list) in [("select", &select.force), ("imply", &select.suggest)] {
            for target in list {
                text.push_str(&format!("\t{word} {}\n", self.positive(target)?));
            }
        }
        Ok(text)
    }

    fn range_line(option: &ConfigOption) -> String {
        match option.spec.range.as_deref() {
            Some([low, high]) => {
                let show = |v: &Value| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                format!("\trange {} {}\n", show(low), show(high))
            }
            _ => String::new(),
        }
    }

    fn option_depends_lines(&self, option: &ConfigOption) -> Result<String, String> {
        let written = option.spec.depends.as_ref();
        let Some(enable) = self
            .options
            .get("enable")
            .filter(|_| option.key != "enable")
        else {
            return self.depends_lines(written);
        };
        let mut text = format!("\tdepends on {}\n", enable.symbol);
        if let Some(depends) =
            written.filter(|depends| depends.all.iter().any(|item| item == "enable"))
        {
            let mut depends = depends.clone();
            depends.all.retain(|item| item != "enable");
            text.push_str(&self.depends_lines(Some(&depends))?);
        } else {
            text.push_str(&self.depends_lines(written)?);
        }
        Ok(text)
    }

    fn option_block(&self, option: &ConfigOption) -> Result<String, String> {
        let spec = &option.spec;
        if spec.kind == OptionType::Enum {
            return self.enum_block(option);
        }
        let mut text = format!("config {}\n", option.symbol);
        match &spec.title {
            Some(title) => text.push_str(&format!("\t{} {}\n", spec.kind.as_str(), quote(title))),
            None => text.push_str(&format!("\t{}\n", spec.kind.as_str())),
        }
        text.push_str(&self.default_lines(option)?);
        text.push_str(&Self::range_line(option));
        text.push_str(&self.option_depends_lines(option)?);
        text.push_str(&self.select_lines(option)?);
        if let Some(description) = &spec.description {
            text.push_str(&help_block(description));
        }
        Ok(text)
    }

    /// `choice` with one bool per value, then the string symbol.
    fn enum_block(&self, option: &ConfigOption) -> Result<String, String> {
        let spec = &option.spec;
        let title = spec
            .title
            .as_deref()
            .ok_or_else(|| format!("enum {} needs a title", option.key))?;
        let mut text = format!("choice\n\tprompt {}\n", quote(title));
        if spec.default.is_none() {
            return Err(format!("enum {} needs a default", option.key));
        }
        text.push_str(&self.default_lines(option)?);
        text.push_str(&self.option_depends_lines(option)?);
        if let Some(description) = &spec.description {
            text.push_str(&help_block(description));
        }
        for value in &option.values {
            let title = value.spec.title.as_deref().unwrap_or(&value.name);
            text.push_str(&format!(
                "\nconfig {}\n\tbool {}\n",
                value.symbol,
                quote(title)
            ));
            text.push_str(&self.depends_lines(value.spec.depends.as_ref())?);
        }
        text.push_str(&format!(
            "\nendchoice\n\nconfig {}\n\tstring\n",
            option.symbol
        ));
        text.push_str(&self.option_depends_lines(option)?);
        for value in &option.values {
            text.push_str(&format!(
                "\tdefault {} if {}\n",
                quote(&value.name),
                value.symbol
            ));
        }
        Ok(text)
    }

    /// The feature's `Kconfig` (spec §5.2, §3).
    pub fn kconfig(&self) -> Result<String, String> {
        let blocks = self
            .options
            .list
            .iter()
            .map(|o| self.option_block(o))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(format!(
            "{SPDX_LINE}\n# {BUILD_MARKER}\n\n{}",
            blocks.join("\n")
        ))
    }

    fn when_symbol(&self, when: &str) -> Result<&str, String> {
        self.key_symbol(when)
    }

    /// The bindgen allowlists on the branch `branch` (`None`: a branch without
    /// a line in the kernel types golden): the kernel types of the golden for
    /// it, then the types of the `allowlist_file` headers, the variables and
    /// functions written in `[rust.bindgen]`, then those derived from the Rust
    /// uses of the output, then those of the headers, then
    /// the functions that the object glue defines in C for Rust to call, each
    /// name once.
    fn bindgen_allowlist(
        &self,
        bindgen: &super::objects::FeatureBindings,
        branch: Option<&str>,
    ) -> super::bindgen_names::HeaderNames {
        fn add(list: &mut Vec<String>, names: &[String]) {
            for name in names {
                if !list.contains(name) {
                    list.push(name.clone());
                }
            }
        }
        let mut types: Vec<String> = branch
            .and_then(|branch| bindgen.kernel_types.get(branch))
            .map(|names| names.iter().cloned().collect())
            .unwrap_or_default();
        let (mut vars, mut functions) = (bindgen.vars.clone(), bindgen.functions.clone());
        add(&mut vars, &bindgen.derived.vars);
        add(&mut functions, &bindgen.derived.functions);
        add(&mut types, &bindgen.file_names.types);
        add(&mut vars, &bindgen.file_names.vars);
        add(&mut functions, &bindgen.file_names.functions);
        for glue in self
            .build
            .object
            .iter()
            .filter_map(|o| o.get_ref().derived_glue.as_ref())
        {
            add(&mut functions, &glue.c_functions());
        }
        super::bindgen_names::HeaderNames {
            types,
            vars,
            functions,
        }
    }

    /// The bindgen command of the feature on the branch `branch` (`None`: a
    /// branch without kernel types), reading `input`. A branch that would
    /// allowlist nothing gets an allowlist that matches no name: bindgen
    /// without one generates everything.
    fn bindgen_command(
        &self,
        bindgen: &super::objects::FeatureBindings,
        branch: Option<&str>,
        input: &str,
    ) -> String {
        let super::bindgen_names::HeaderNames {
            mut types,
            vars,
            functions,
        } = self.bindgen_allowlist(bindgen, branch);
        if types.is_empty() && vars.is_empty() && functions.is_empty() {
            types.push(crate::kmi::kernel_types::NO_MATCH.to_string());
        }
        let mut items = Vec::new();
        let mut allowlists = String::new();
        for (kind, names) in [("type", &types), ("var", &vars), ("function", &functions)] {
            if !names.is_empty() {
                items.push(format!("{kind}s"));
                allowlists.push_str(&format!(" --allowlist-{kind} '{}'", names.join("|")));
            }
        }
        let items = items.join(",");
        let ctypes = self
            .build
            .ctypes_prefix
            .as_ref()
            .map(|prefix| format!(" --ctypes-prefix {prefix}"))
            .unwrap_or_default();
        format!(
            "$(BINDGEN) $(src)/{input} --use-core{ctypes} --no-layout-tests --no-derive-debug --no-doc-comments --rust-target 1.68 --no-recursive-allowlist --generate {items}{allowlists} -o $@ -- $(filter-out $(CC_FLAGS_LTO),$(c_flags)) -fno-builtin -D__BINDGEN__"
        )
    }

    /// The `cmd_lunar_feature_bindgen` lines: one command, or with kernel
    /// types one per branch of the golden, chosen by the kernel version, and
    /// one for the other branches.
    fn bindgen_lines(
        &self,
        bindgen: &super::objects::FeatureBindings,
        input: &str,
    ) -> Result<String, String> {
        // With nothing named at all, the command allowlists a type name that cannot
        // match, so that bindgen never generates everything; the build then derives
        // the kernel types the feature needs.
        if bindgen.kernel_types.is_empty() {
            return Ok(format!(
                "cmd_lunar_feature_bindgen = {}\n",
                self.bindgen_command(bindgen, None, input)
            ));
        }
        let mut text = String::new();
        let mut versions = BTreeSet::new();
        for (index, branch) in bindgen.kernel_types.keys().enumerate() {
            let version = branch_version(branch).ok_or_else(|| {
                format!(
                    "{}: branch {branch:?} must be androidNN-major.minor",
                    crate::kmi::kernel_types::FILE
                )
            })?;
            if !versions.insert(version.clone()) {
                return Err(format!(
                    "{}: two branches have kernel version {version}; Kbuild cannot tell them apart",
                    crate::kmi::kernel_types::FILE
                ));
            }
            let keyword = if index == 0 { "ifeq" } else { "else ifeq" };
            text.push_str(&format!(
                "{keyword} ($(VERSION).$(PATCHLEVEL),{version})\ncmd_lunar_feature_bindgen = {}\n",
                self.bindgen_command(bindgen, Some(branch), input)
            ));
        }
        text.push_str(&format!(
            "else\ncmd_lunar_feature_bindgen = {}\nendif\n",
            self.bindgen_command(bindgen, None, input)
        ));
        Ok(text)
    }

    /// Kbuild parts 2 to 4 (spec §4.2): `ccflags-y`, the objects, the
    /// subdirectories.
    fn kbuild_body(&self) -> Result<String, String> {
        let flags = &self.build.flags;
        let ccflags: Vec<String> = flags
            .include_dirs
            .iter()
            .map(|d| format!("-I$(srctree)/{d}"))
            .chain(
                flags
                    .local_include_dirs
                    .iter()
                    .map(|d| format!("-I$(src)/{d}")),
            )
            .chain(flags.cflags.iter().cloned())
            .collect();
        let mut text = String::new();
        if !ccflags.is_empty() {
            text.push_str(&format!("ccflags-y += {}\n", ccflags.join(" ")));
        }
        if !self.build.links.is_empty() {
            let externs: Vec<String> = self
                .build
                .links
                .iter()
                .map(|name| format!("--extern {name}"))
                .collect();
            text.push_str(&format!("rustflags-y += {}\n", externs.join(" ")));
        }
        if self.manifest.ext.is_some() {
            text.push_str(&crate::build::ext::kbuild_lines(&self.id));
        }
        if let Some(bindgen) = self.build.rust.as_ref().and_then(|r| r.bindgen.as_ref())
            && let Some(dir) = self.build.bindgen_dir()
        {
            // With helpers, bindgen reads the header that the staging writes
            // to declare them beside the written one.
            let input = match self.build.glue_helpers().next() {
                Some(_) => super::objects::HELPER_BINDGEN_HEADER,
                None => bindgen.header.as_str(),
            };
            let commands = self.bindgen_lines(bindgen, input)?;
            // The output goes to the object directory, in the FFI boundary of
            // the header: in the builtin form the source tree is read-only in
            // the container runner. Listing it in `targets` makes kbuild
            // create its directory and read its .cmd file back.
            let bindings = format!("{dir}/{FFI_BINDINGS_OUTPUT}");
            text.push_str(&format!(
                "quiet_cmd_lunar_feature_bindgen = BINDGEN $@\n{commands}targets += {bindings}\n$(obj)/{bindings}: $(src)/{input} FORCE\n\t$(call if_changed_dep,lunar_feature_bindgen)\n"));
            for source in self
                .build
                .object
                .iter()
                .flat_map(|o| o.get_ref().all_sources())
                .filter(|s| s.ends_with(".rs"))
            {
                text.push_str(&format!(
                    "$(obj)/{}.o: $(obj)/{bindings}\n",
                    stem(source).unwrap()
                ));
            }
        }
        for (index, object) in self.build.object.iter().enumerate() {
            text.push_str(&self.object_lines(object.get_ref(), index)?);
        }
        for subdir in &self.build.subdir {
            let subdir = subdir.get_ref();
            text.push_str(&format!(
                "obj-$(CONFIG_{}) += {}/\n",
                self.when_symbol(&subdir.when)?,
                subdir.path.trim_end_matches('/')
            ));
        }
        if let Some(extra) = &self.build.flags.kbuild_extra {
            for line in extra.lines() {
                text.push_str(line.trim_end());
                text.push('\n');
            }
        }
        Ok(text)
    }

    fn object_lines(&self, object: &Object, index: usize) -> Result<String, String> {
        let dot_o = |path: &String| -> Result<String, String> {
            stem(path)
                .map(|s| format!("{s}.o"))
                .ok_or_else(|| format!("source {path} is not a .c, .S or .rs file"))
        };
        let objects = |paths: &[String]| -> Result<String, String> {
            Ok(paths
                .iter()
                .map(dot_o)
                .collect::<Result<Vec<_>, _>>()?
                .join(" "))
        };
        let flags = |dirs: &[String], cflags: &[String]| -> Vec<String> {
            dirs.iter()
                .map(|d| format!("-I$(src)/{d}"))
                .chain(cflags.iter().cloned())
                .collect()
        };
        let mut text = format!(
            "obj-$(CONFIG_{}) += {}.o\n",
            self.when_symbol(&object.when)?,
            object.name
        );
        if !object.is_single() {
            // `lunar check` rejects such a source; a file the build tool generates into a
            // single-file object would make it composite here.
            if let Some(source) = object
                .all_sources()
                .find(|source| stem(source) == Some(object.name.as_str()))
            {
                return Err(format!(
                    "composite object {0} must not contain {source}: Kbuild would make {0}.o depend on itself; give {source} a name other than the object's",
                    object.name
                ));
            }
            text.push_str(&format!(
                "{}-y := {}\n",
                object.name,
                objects(&object.sources)?
            ));
        }
        let object_flags = flags(&object.local_include_dirs, &object.cflags);
        for source in &object.sources {
            if !object_flags.is_empty() {
                text.push_str(&format!(
                    "CFLAGS_{} += {}\n",
                    dot_o(source)?,
                    object_flags.join(" ")
                ));
            }
        }
        for part in &object.part {
            let mut part_text = format!(
                "{}-$(CONFIG_{}) += {}\n",
                object.name,
                self.when_symbol(&part.when)?,
                objects(&part.sources)?
            );
            // Object-level flags apply to every source of the object (spec
            // §4.1), the part's own ones follow on the same line.
            let mut line = object_flags.clone();
            line.extend(flags(&part.local_include_dirs, &part.cflags));
            if !line.is_empty() {
                for source in &part.sources {
                    part_text.push_str(&format!(
                        "CFLAGS_{} += {}\n",
                        dot_o(source)?,
                        line.join(" ")
                    ));
                }
            }
            text.push_str(&branch_lines(part.branches.as_deref(), part_text)?);
        }
        text.push_str(&self.contribution_lines(object)?);
        if let Some(prefix) = &object.symbol_prefix {
            let name = &object.name;
            let ident: String = name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            // The index also distinguishes names such as a.b and a_b.
            let cmd = format!("lunar_prefix_{index}_{ident}");
            text.push_str(&format!(
                "always-$(CONFIG_{}) += {name}.prefix-ok\ntargets += {name}.prefix-ok\n\nquiet_cmd_{cmd} = CHECK   $<\n      cmd_{cmd} = \\\n\tbad=$$($(NM) --defined-only --extern-only $< | \\\n\t\tawk '$$3 !~ /^(__export_symbol_|__cfi_)?{prefix}/ && \\\n\t\t     $$3 != \"__llvm_fs_discriminator__\" {{ print $$3 }}'); \\\n\tif [ -n \"$$bad\" ]; then \\\n\t\techo \"$<: global symbols without the {prefix} prefix:\" $$bad >&2; \\\n\t\texit 1; \\\n\tfi; \\\n\ttouch $@\n\n$(obj)/{name}.prefix-ok: $(obj)/{name}.o FORCE\n\t$(call if_changed,{cmd})\n",
                self.when_symbol(&object.when)?
            ));
        }
        branch_lines(object.branches.as_deref(), text)
    }

    /// The lines of the contributors' entries for `object`: each entry is
    /// a part of the object, built when the contributor's `when` is on, in
    /// whatever form the host builds the object.
    fn contribution_lines(&self, object: &Object) -> Result<String, String> {
        let mut text = String::new();
        for contributor in &self.contributors {
            let dir = contrib_dir(&contributor.id);
            let flags = &contributor.build.flags;
            for entry in contributor
                .build
                .contribute
                .iter()
                .map(|e| e.get_ref())
                .filter(|e| e.host == self.id && e.object == object.name)
            {
                if object.is_single() {
                    return Err(format!(
                        "{} contributes to object {}, a single-file object",
                        contributor.id, object.name
                    ));
                }
                let mut objects = Vec::new();
                for source in &entry.sources {
                    // The crate root of a Rust entry is staged under its
                    // own name ([`contributed_root`]); the staged name
                    // stays.
                    let staged;
                    let source = if source == RUST_ROOT {
                        staged = contributed_root(&contributor.id);
                        &staged
                    } else {
                        source
                    };
                    match stem(source) {
                        Some(stem) => objects.push(format!("{dir}/{stem}.o")),
                        None => {
                            return Err(format!(
                                "{}: contributed source {source} is not a .c, .S or .rs file",
                                contributor.id
                            ));
                        }
                    }
                }
                let symbol = contributor
                    .when_symbol(&entry.when)
                    .map_err(|err| format!("{}: {err}", contributor.id))?;
                let enabled = format!("$(subst m,y,$(CONFIG_{symbol}))");
                let mut entry_text =
                    format!("{}-{enabled} += {}\n", object.name, objects.join(" "));
                if !entry.host_include_dirs.is_empty() {
                    let includes = std::iter::once("-I$(src)".to_string())
                        .chain(
                            entry
                                .host_include_dirs
                                .iter()
                                .map(|d| format!("-I$(src)/{dir}/{}", d.trim_end_matches('/'))),
                        )
                        .collect::<Vec<_>>()
                        .join(" ");
                    entry_text.push_str(&format!("ccflags-{enabled} += {includes}\n"));
                }
                let line: Vec<String> = std::iter::once("-I$(src)".to_string())
                    .chain(
                        flags
                            .include_dirs
                            .iter()
                            .map(|d| format!("-I$(srctree)/{d}")),
                    )
                    .chain(
                        flags
                            .local_include_dirs
                            .iter()
                            .chain(&entry.local_include_dirs)
                            .map(|d| format!("-I$(src)/{dir}/{}", d.trim_end_matches('/'))),
                    )
                    .chain(flags.cflags.iter().chain(&entry.cflags).cloned())
                    .collect();
                for (source, file) in entry.sources.iter().zip(&objects) {
                    // kbuild applies CFLAGS_ to C and AFLAGS_ to assembler,
                    // and neither to rustc.
                    let kind = if source.ends_with(".S") {
                        "AFLAGS"
                    } else if source.ends_with(".rs") {
                        continue;
                    } else {
                        "CFLAGS"
                    };
                    entry_text.push_str(&format!("{kind}_{file} += {}\n", line.join(" ")));
                }
                text.push_str(&format!("# contribution of {}\n", contributor.id));
                text.push_str(&branch_lines(entry.branches.as_deref(), entry_text)?);
            }
        }
        Ok(text)
    }

    fn kbuild_header() -> String {
        format!("{SPDX_LINE}\n# {BUILD_MARKER}\n")
    }

    /// The builtin `Kbuild` (spec §4.2).
    pub fn kbuild(&self) -> Result<String, String> {
        Ok(format!("{}{}", Self::kbuild_header(), self.kbuild_body()?))
    }

    /// The module form's `Kbuild` (spec §5.4): the header, the version
    /// macros in `ccflags-y`, then the builtin parts 2 to 4.
    pub fn module_kbuild(&self, macro_ccflags: &str) -> Result<String, String> {
        Ok(format!(
            "{}ccflags-y += {macro_ccflags}\n{}{}",
            Self::kbuild_header(),
            self.contributed_defines(),
            self.kbuild_body()?
        ))
    }

    /// The options of this host that `contributor`'s enable selects.
    pub fn selected_by(&self, contributor: &V2Feature) -> Vec<&ConfigOption> {
        contributor
            .enable_selects()
            .iter()
            .filter_map(|symbol| self.options.list.iter().find(|o| &o.symbol == symbol))
            .collect()
    }

    /// The module form passes the options that contributors select as make
    /// variables, which reach neither C nor Rust; each bool one also becomes
    /// a define so that `IS_ENABLED(CONFIG_<SYM>)` sees it, and a cfg so that
    /// `#[cfg(CONFIG_<SYM>)]` sees it, once per symbol.
    fn contributed_defines(&self) -> String {
        let mut symbols: Vec<&str> = Vec::new();
        for contributor in &self.contributors {
            for option in self.selected_by(contributor) {
                if option.spec.kind == OptionType::Bool
                    && !symbols.contains(&option.symbol.as_str())
                {
                    symbols.push(&option.symbol);
                }
            }
        }
        symbols
            .iter()
            .map(|symbol| {
                format!(
                    "ccflags-$(CONFIG_{symbol}) += -DCONFIG_{symbol}=1\nrustflags-$(CONFIG_{symbol}) += --cfg CONFIG_{symbol}\n"
                )
            })
            .collect()
    }

    /// The modinfo blocks (in place of a generated modinfo header), only
    /// with `generate_modinfo`: for every non-Rust object whose `modinfo`
    /// is not `"none"`, its `modinfo_into` source (default the first) and the text
    /// appended to the staged copy of it: the `feature` and `origin` tags, after a generated
    /// line for each of `MODULE_DESCRIPTION` (the feature's `name`),
    /// `MODULE_AUTHOR` (each of `authors`) and `MODULE_LICENSE` (the
    /// feature's license) that the object's sources do not state
    /// ([`Object::stated`]). Appending keeps the line numbers
    /// of the source and puts the macros after every `pr_fmt` definition and
    /// every `__COUNTER__` use in it, so neither changes.
    pub fn modinfo_appends(&self) -> Result<Vec<(String, String)>, String> {
        if !self.generate_modinfo {
            return Ok(Vec::new());
        }
        let m = &self.manifest;
        let kind = match m.origin.kind {
            OriginKind::Original => "original",
            OriginKind::Backport => "backport",
            OriginKind::Reverse => "reverse",
            OriginKind::Import => "import",
        };
        let vendor = m.origin.vendor.as_deref().unwrap_or(&self.vendor);
        let mut appends = Vec::new();
        for object in &self.build.object {
            let object = object.get_ref();
            if !object.appends_modinfo() {
                continue;
            }
            let into = object
                .modinfo_into
                .clone()
                .unwrap_or_else(|| object.sources[0].clone());
            if !into.ends_with(".c") {
                return Err(format!(
                    "object {}: the modinfo block is appended to {into}, which is not a .c source; set modinfo_into to one",
                    object.name
                ));
            }
            if self.build.flags.generated.contains(&into) {
                return Err(format!(
                    "object {}: the modinfo block cannot be appended to the generated source {into}",
                    object.name
                ));
            }
            let mut text = format!("\n/* {BUILD_MARKER} */\n#include <linux/module.h>\n");
            let stated = &object.stated;
            if stated.description.is_none() {
                text.push_str(&format!("MODULE_DESCRIPTION({});\n", quote(&m.name)));
            }
            if stated.authors.is_none() {
                for author in m.authors.iter().flatten() {
                    text.push_str(&format!("MODULE_AUTHOR({});\n", quote(author)));
                }
            }
            if stated.license.is_none() {
                let license = m.spdx().and_then(module_license).ok_or_else(|| {
                    format!(
                        "object {}: its sources state no MODULE_LICENSE and the feature's license {} has no MODULE_LICENSE mapping; write MODULE_LICENSE in a source of it",
                        object.name,
                        m.spdx().map_or_else(|| "is unknown".to_string(), |s| format!("{s:?}"))
                    )
                })?;
                text.push_str(&format!("MODULE_LICENSE({});\n", quote(license)));
            }
            text.push_str(&format!(
                "MODULE_INFO(feature, {});\nMODULE_INFO(origin, {});\n",
                quote(&self.id),
                quote(&format!("{kind}/{vendor}"))
            ));
            appends.push((into, text));
        }
        Ok(appends)
    }

    /// The fragment lines of `[preset]` in written order (spec §2.6, §5.3),
    /// one `CONFIG_<SYMBOL>=<value>` each.
    pub fn fragment_lines(&self) -> Result<Vec<String>, String> {
        self.preset_lines(false)
    }

    /// The fragment lines of the module form of a `module_kconfig` feature,
    /// whose options are in the kernel's `.config` too: the
    /// [`fragment_lines`](Self::fragment_lines) with a tristate `true` as
    /// `m`.
    pub fn module_fragment_lines(&self) -> Result<Vec<String>, String> {
        self.preset_lines(true)
    }

    fn preset_lines(&self, module: bool) -> Result<Vec<String>, String> {
        Ok(self
            .preset_entries(module)?
            .into_iter()
            .map(|(_, line)| line)
            .collect())
    }

    /// The fragment lines of [`fragment_lines`](Self::fragment_lines)
    /// (`module`: of [`module_fragment_lines`](Self::module_fragment_lines)),
    /// each with the `[preset]` key that writes it.
    pub fn preset_entries(&self, module: bool) -> Result<Vec<(String, String)>, String> {
        let mut lines = Vec::new();
        for (key, value) in self.manifest.preset_in_order() {
            let value = value.get_ref();
            let Some(option) = self.options.get(key) else {
                let text = match value {
                    Value::String(s) => s.clone(),
                    Value::Integer(n) => n.to_string(),
                    other => return Err(format!("[preset] {key}: {other} is not a config value")),
                };
                lines.push((key.to_string(), format!("CONFIG_{key}={text}")));
                continue;
            };
            let bad = || format!("[preset] {key}: {value} does not fit option {key}");
            let line = match (option.spec.kind, value) {
                (OptionType::Bool, Value::Boolean(b)) => {
                    format!("CONFIG_{}={}", option.symbol, if *b { "y" } else { "n" })
                }
                (OptionType::Tristate, Value::Boolean(b)) => {
                    let value = match (*b, module) {
                        (false, _) => "n",
                        (true, false) => "y",
                        (true, true) => "m",
                    };
                    format!("CONFIG_{}={value}", option.symbol)
                }
                (OptionType::Tristate | OptionType::Hex, Value::String(s)) => {
                    format!("CONFIG_{}={s}", option.symbol)
                }
                (OptionType::String, Value::String(s)) => {
                    format!("CONFIG_{}={}", option.symbol, quote(s))
                }
                (OptionType::Int, Value::Integer(n)) => format!("CONFIG_{}={n}", option.symbol),
                (OptionType::Enum, Value::String(s)) => {
                    format!("CONFIG_{}=y", option.value(s).ok_or_else(bad)?.symbol)
                }
                _ => return Err(bad()),
            };
            lines.push((key.to_string(), line));
        }
        Ok(lines)
    }

    /// The `make` arguments of the module form (spec §5.4): every `[preset]`
    /// entry of the feature's own options, a tristate `true` or `"m"` as
    /// `=m`, bool `true` as `=y`, strings (unquoted) and numbers as they are; `false`
    /// is left out, kernel symbols too.
    pub fn module_args(&self) -> Result<Vec<String>, String> {
        let mut args = Vec::new();
        for (key, value) in self.manifest.preset_in_order() {
            let Some(option) = self.options.get(key) else {
                continue;
            };
            let symbol = &option.symbol;
            match (option.spec.kind, value.get_ref()) {
                (OptionType::Tristate, Value::Boolean(false)) => {}
                (OptionType::Tristate, Value::Boolean(true) | Value::String(_)) => {
                    args.push(format!("CONFIG_{symbol}=m"));
                }
                (OptionType::Bool, Value::Boolean(true)) => args.push(format!("CONFIG_{symbol}=y")),
                (OptionType::Bool, Value::Boolean(false)) => {}
                // Raw, as auto.conf writes strings since v5.18; one argument.
                (OptionType::String, Value::String(s)) => args.push(format!("CONFIG_{symbol}={s}")),
                (OptionType::Hex, Value::String(s)) => args.push(format!("CONFIG_{symbol}={s}")),
                (OptionType::Int, Value::Integer(n)) => args.push(format!("CONFIG_{symbol}={n}")),
                (OptionType::Enum, Value::String(s)) => {
                    let member = option
                        .value(s)
                        .ok_or_else(|| format!("[preset] {key}: {s} is not a value"))?;
                    args.push(format!("CONFIG_{}=y", member.symbol));
                }
                (_, other) => return Err(format!("[preset] {key}: {other} does not fit")),
            }
        }
        Ok(args)
    }

    /// The generated files of one mode, as (file name, text) in the order
    /// `lunar vendor render` prints them. `macro_ccflags` is used by the
    /// module form only.
    pub fn files(
        &self,
        module: bool,
        macro_ccflags: &str,
    ) -> Result<Vec<(String, String)>, String> {
        let mut files = Vec::new();
        if module {
            files.push((KBUILD_FILE.to_string(), self.module_kbuild(macro_ccflags)?));
        } else {
            files.push((KCONFIG_FILE.to_string(), self.kconfig()?));
            files.push((KBUILD_FILE.to_string(), self.kbuild()?));
        }
        if let Some(dir) = self.build.bindgen_dir() {
            files.push((
                format!("{dir}/{FFI_BINDINGS}"),
                self.bindings_include(dir, module),
            ));
        }
        Ok(files)
    }

    /// The staged `ffi_bindings.rs` of a feature with `[rust.bindgen]`, in
    /// `dir`, the FFI boundary of the bindgen header, whose sources include
    /// it: it includes the bindgen output from the same directory of the
    /// object directory. The module form builds in its staged directory, so
    /// the relative path reaches it. The builtin form builds in the kernel's
    /// output tree, whose absolute path kbuild gives rustc as `OBJTREE`, the
    /// way the kernel's own crates include their bindings.
    fn bindings_include(&self, dir: &str, module: bool) -> String {
        let target = if module {
            format!("\"{FFI_BINDINGS_OUTPUT}\"")
        } else {
            format!(
                "concat!(env!(\"OBJTREE\"), \"/{LUNAR_DIR}/{}/{dir}/{FFI_BINDINGS_OUTPUT}\")",
                tree_dir(&self.id)
            )
        };
        format!("// SPDX-License-Identifier: GPL-2.0\n// {BUILD_MARKER}\ninclude!({target});\n")
    }
}

fn branch_lines(branches: Option<&[String]>, text: String) -> Result<String, String> {
    let Some(branches) = branches else {
        return Ok(text);
    };
    let versions = branches
        .iter()
        .map(|branch| {
            branch_version(branch)
                .ok_or_else(|| format!("branch {branch:?} must be androidNN-major.minor"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let condition = match versions.as_slice() {
        [] => {
            return Err(
                "branches must not be empty; omit it to build on all supported branches"
                    .to_string(),
            );
        }
        [version] => format!("ifeq ($(VERSION).$(PATCHLEVEL),{version})"),
        _ => format!(
            "ifneq ($(filter {},$(VERSION).$(PATCHLEVEL)),)",
            versions.join(" ")
        ),
    };
    Ok(format!("{condition}\n{text}endif\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"
name = "Test feature"
authors = ["A <a@example.com>", "B"]
license = { spdx = "BSD-3-Clause OR GPL-2.0-only" }
[origin]
kind = "reverse"
vendor = "xiaomi"
basis = ["x"]
[support]
modes = ["builtin", "module"]
branches = ["*"]
"#;

    fn feature(config: &str, build: &str, preset: &str) -> V2Feature {
        let mut build = BuildSpec::parse(build).unwrap();
        let paths = build
            .object
            .iter()
            .flat_map(|object| object.get_ref().all_sources().cloned())
            .collect::<Vec<_>>();
        if super::super::derive::has_rust(&paths) {
            build.links = vec!["lunar".to_string(), "lunar_core".to_string()];
        }
        build.ctypes_prefix = Some("::lunar::ffi".to_string());
        V2Feature {
            id: "a/b".to_string(),
            manifest: Manifest::parse(&format!("{MANIFEST}[preset]\n{preset}")).unwrap(),
            options: Options::parse("a/b", config).unwrap(),
            build,
            vendor: "lunar".to_string(),
            generate_modinfo: false,
            contributors: Vec::new(),
            facts: Default::default(),
        }
    }

    fn kconfig(config: &str) -> String {
        feature(config, "", "")
            .kconfig()
            .unwrap()
            .split_once("to regenerate.\n\n")
            .unwrap()
            .1
            .to_string()
    }

    /// Sets the kernel types golden of the `[rust.bindgen]` of `f`.
    fn kernel_types(f: &mut V2Feature, branches: &[(&str, &[&str])]) {
        let bindgen = f
            .build
            .rust
            .as_mut()
            .and_then(|rust| rust.bindgen.as_mut())
            .unwrap();
        bindgen.kernel_types = branches
            .iter()
            .map(|(branch, names)| {
                (
                    (*branch).to_string(),
                    names.iter().map(|n| (*n).to_string()).collect(),
                )
            })
            .collect();
    }

    #[test]
    fn the_rust_runtime_names_the_crates_and_the_ctypes_prefix() {
        let mut runtime = crate::build::rust_runtime::lunar();
        runtime.feature = "core/rt".to_string();
        runtime.declared.crates = vec!["rt".to_string(), "rt_core".to_string()];
        runtime.declared.ctypes_prefix = "::rt::ffi".to_string();
        let kbuild = |id: &str| {
            let mut f = feature(
                "[enable]\ntype = \"tristate\"\n",
                "[rust.bindgen]\nheader = \"real.h\"\n[[object]]\nname = \"helper\"\nsources = [\"main.rs\", \"shim.c\"]\nwhen = \"enable\"\n",
                "enable = true\n",
            );
            let paths = ["main.rs".to_string(), "shim.c".to_string()];
            super::super::derive::build(
                id,
                &paths,
                &mut f.build,
                None,
                &Default::default(),
                Some(&runtime),
                &mut Default::default(),
            );
            f.kbuild().unwrap()
        };
        let text = kbuild("a/b");
        assert!(
            text.contains("\nrustflags-y += --extern rt --extern rt_core\n"),
            "{text}"
        );
        assert!(
            text.contains(" --use-core --ctypes-prefix ::rt::ffi "),
            "{text}"
        );
        assert!(!text.contains("lunar_core") && !text.contains("::lunar::ffi"));
        // The provider links no crate of its own runtime.
        assert!(!kbuild("core/rt").contains("rustflags-y"));
    }

    #[test]
    fn feature_bindgen_uses_real_headers_and_serializes_before_rust() {
        let mut f = feature(
            "[enable]\ntype = \"tristate\"\n",
            r#"
[rust.bindgen]
header = "real_walt.h"
[[object]]
name = "helper"
sources = ["main.rs", "shim.c"]
when = "enable"
"#,
            "enable = true\n",
        );
        kernel_types(
            &mut f,
            &[("android16-6.12", &["walt_task_struct", "walt_rq"])],
        );
        for text in [f.kbuild().unwrap(), f.module_kbuild("").unwrap()] {
            assert!(text.contains("$(BINDGEN) $(src)/real_walt.h"));
            // C types come from the lunar crate, whose c_long and c_ulong are the kernel's isize
            // and usize, not core::ffi's i64 and u64.
            assert!(text.contains(" --use-core --ctypes-prefix ::lunar::ffi "));
            assert!(!text.contains("core::ffi"));
            // The kernel types of the golden on its branch; on the others an allowlist
            // that matches nothing, as bindgen without one generates everything.
            assert!(text.contains("quiet_cmd_lunar_feature_bindgen = BINDGEN $@\nifeq ($(VERSION).$(PATCHLEVEL),6.12)\ncmd_lunar_feature_bindgen = $(BINDGEN) "));
            assert!(text.contains("--no-recursive-allowlist --generate types --allowlist-type 'walt_rq|walt_task_struct' -o $@"));
            assert!(text.contains("\nelse\ncmd_lunar_feature_bindgen = $(BINDGEN) "));
            assert!(text.contains("--no-recursive-allowlist --generate types --allowlist-type 'lunar_kernel_types_none' -o $@"));
            assert!(text.contains(" -D__BINDGEN__\nendif\ntargets += "));
            assert!(text.contains(concat!(
                "targets += ffi/ffi_bindings_generated.rs\n",
                "$(obj)/ffi/ffi_bindings_generated.rs: $(src)/real_walt.h FORCE\n",
                "\t$(call if_changed_dep,lunar_feature_bindgen)\n"
            )));
            assert!(text.contains("$(obj)/main.o: $(obj)/ffi/ffi_bindings_generated.rs"));
            assert!(!text.contains("shim.o: $(obj)/ffi/"));
            // Nothing is generated into the source tree.
            assert!(!text.contains("$(src)/ffi/"));
        }
        // One command per branch of the golden; the types of the headers on each.
        kernel_types(
            &mut f,
            &[
                ("android16-6.12", &["walt_rq"]),
                ("android17-6.18", &["walt_rq", "rq_flags"]),
            ],
        );
        f.build
            .rust
            .as_mut()
            .and_then(|rust| rust.bindgen.as_mut())
            .unwrap()
            .file_names
            .types = vec!["hdr".to_string(), "walt_rq".to_string()];
        let text = f.kbuild().unwrap();
        let commands: Vec<&str> = text
            .lines()
            .filter(|l| {
                l.starts_with("ifeq")
                    || l.starts_with("else")
                    || l.starts_with("endif")
                    || l.contains("--allowlist-type")
            })
            .collect();
        assert_eq!(commands.len(), 7, "{text}");
        assert_eq!(commands[0], "ifeq ($(VERSION).$(PATCHLEVEL),6.12)");
        assert!(commands[1].contains("--allowlist-type 'walt_rq|hdr' -o"));
        assert_eq!(commands[2], "else ifeq ($(VERSION).$(PATCHLEVEL),6.18)");
        assert!(commands[3].contains("--allowlist-type 'rq_flags|walt_rq|hdr' -o"));
        assert_eq!(commands[4], "else");
        assert!(commands[5].contains("--allowlist-type 'hdr|walt_rq' -o"));
        assert_eq!(commands[6], "endif");
        // Without a golden, one command as before.
        kernel_types(&mut f, &[]);
        let text = f.kbuild().unwrap();
        assert!(!text.contains("ifeq ($(VERSION)"));
        assert!(text.contains("cmd_lunar_feature_bindgen = $(BINDGEN) $(src)/real_walt.h"));
        assert!(text.contains("--allowlist-type 'hdr|walt_rq' -o"));
        // Two branches of one kernel version cannot be told apart.
        kernel_types(
            &mut f,
            &[("android15-6.6", &["a"]), ("android16-6.6", &["b"])],
        );
        assert!(
            f.kbuild()
                .unwrap_err()
                .contains("two branches have kernel version 6.6")
        );
    }

    #[test]
    fn feature_bindgen_stages_an_include_of_the_object_directory_output() {
        let f = feature(
            "[enable]\ntype = \"tristate\"\n",
            r#"
[rust.bindgen]
header = "ffi/state.h"
functions = ["read_state"]
[[object]]
name = "leaf"
sources = ["leaf.rs"]
when = "enable"
"#,
            "enable = true\n",
        );
        let staged = |module| -> Vec<(String, String)> {
            f.files(module, "")
                .unwrap()
                .into_iter()
                .filter(|(name, _)| name.ends_with(".rs"))
                .collect()
        };
        let header = "// SPDX-License-Identifier: GPL-2.0\n// @generated by lunar. Do not edit; run \"lunar build\" to regenerate.\n";
        // The builtin form builds lunar/<ID>/ in the output tree.
        assert_eq!(
            staged(false),
            [(
                "ffi/ffi_bindings.rs".to_string(),
                format!(
                    "{header}include!(concat!(env!(\"OBJTREE\"), \"/lunar/a/b/ffi/ffi_bindings_generated.rs\"));\n"
                )
            )]
        );
        // The module form builds in its staged directory.
        assert_eq!(
            staged(true),
            [(
                "ffi/ffi_bindings.rs".to_string(),
                format!("{header}include!(\"ffi_bindings_generated.rs\");\n")
            )]
        );
    }

    #[test]
    fn feature_bindgen_output_goes_to_the_ffi_boundary_of_its_header() {
        let mut f = feature(
            "[enable]\ntype = \"tristate\"\n",
            r#"
[rust.bindgen]
header = "common/ffi/state.h"
functions = ["state_read"]
[[object]]
name = "first"
sources = ["first/main.rs"]
when = "enable"
[[object]]
name = "second"
sources = ["second/main.rs"]
when = "enable"
"#,
            "enable = \"y\"\n",
        );
        f.build.ffi_dirs = vec!["common/ffi".into(), "ffi".into(), "first/ffi".into()];
        for text in [f.kbuild().unwrap(), f.module_kbuild("").unwrap()] {
            assert!(text.contains(concat!(
                "targets += common/ffi/ffi_bindings_generated.rs\n",
                "$(obj)/common/ffi/ffi_bindings_generated.rs: $(src)/common/ffi/state.h FORCE\n",
            )));
            for root in ["first/main.o", "second/main.o"] {
                assert!(
                    text.contains(&format!(
                        "$(obj)/{root}: $(obj)/common/ffi/ffi_bindings_generated.rs\n"
                    )),
                    "{text}"
                );
            }
            assert!(!text.contains("$(obj)/ffi/"), "{text}");
        }
        let staged = |module| -> Vec<String> {
            f.files(module, "")
                .unwrap()
                .into_iter()
                .filter(|(name, _)| name.ends_with(".rs"))
                .map(|(name, text)| format!("{name}: {}", text.lines().last().unwrap()))
                .collect()
        };
        assert_eq!(
            staged(false),
            [
                "common/ffi/ffi_bindings.rs: include!(concat!(env!(\"OBJTREE\"), \"/lunar/a/b/common/ffi/ffi_bindings_generated.rs\"));"
            ]
        );
        assert_eq!(
            staged(true),
            ["common/ffi/ffi_bindings.rs: include!(\"ffi_bindings_generated.rs\");"]
        );
        // A header in no boundary binds to the root ffi/.
        f.build
            .rust
            .as_mut()
            .unwrap()
            .bindgen
            .as_mut()
            .unwrap()
            .header = "state.h".into();
        assert!(
            f.kbuild()
                .unwrap()
                .contains("targets += ffi/ffi_bindings_generated.rs\n")
        );
    }

    #[test]
    fn feature_bindgen_generates_only_named_variables_and_functions() {
        let mut feature = feature(
            "[enable]\ntype = \"tristate\"\n",
            r#"
[rust.bindgen]
header = "ffi/state.h"
vars = ["SLOTS", "cpu_slots"]
functions = ["install_state", "read_state"]
[[object]]
name = "mixed"
sources = ["other.c", "leaf.rs"]
when = "enable"
"#,
            "enable = true\n",
        );
        kernel_types(&mut feature, &[("android16-6.12", &["state"])]);
        for text in [
            feature.kbuild().unwrap(),
            feature.module_kbuild("").unwrap(),
        ] {
            assert!(text.contains(concat!(
                "--generate types,vars,functions --allowlist-type 'state' ",
                "--allowlist-var 'SLOTS|cpu_slots' --allowlist-function 'install_state|read_state'"
            )));
            assert!(text.contains("$(obj)/leaf.o: $(obj)/ffi/ffi_bindings_generated.rs"));
        }
    }

    #[test]
    fn feature_bindgen_without_types_generates_only_variables_and_functions() {
        let mut feature = feature(
            "[enable]\ntype = \"tristate\"\n",
            r#"
[rust.bindgen]
header = "ffi/state.h"
vars = ["SLOTS", "cpu_slots"]
functions = ["read_state"]
[[object]]
name = "mixed"
sources = ["other.c", "leaf.rs"]
when = "enable"
"#,
            "enable = true\n",
        );
        for text in [
            feature.kbuild().unwrap(),
            feature.module_kbuild("").unwrap(),
        ] {
            assert!(text.contains(concat!(
                "--no-recursive-allowlist --generate vars,functions ",
                "--allowlist-var 'SLOTS|cpu_slots' --allowlist-function 'read_state' -o $@"
            )));
            assert!(!text.contains("--allowlist-type"));
        }
        // With nothing named at all, the command allowlists a type that cannot match,
        // never nothing (bindgen would generate every declaration).
        let bindgen = feature
            .build
            .rust
            .as_mut()
            .and_then(|rust| rust.bindgen.as_mut())
            .unwrap();
        bindgen.vars.clear();
        bindgen.functions.clear();
        // The names derived from the Rust uses of the output follow the written ones.
        bindgen.derived.functions = vec!["read_state".to_string()];
        bindgen.derived.vars = vec!["SLOTS".to_string()];
        let text = feature.kbuild().unwrap();
        assert!(text.contains(concat!(
            "--no-recursive-allowlist --generate vars,functions ",
            "--allowlist-var 'SLOTS' --allowlist-function 'read_state' -o $@"
        )));
        let bindgen = feature
            .build
            .rust
            .as_mut()
            .and_then(|rust| rust.bindgen.as_mut())
            .unwrap();
        bindgen.derived = Default::default();
        let text = feature.kbuild().unwrap();
        assert!(text.contains(&format!(
            "--no-recursive-allowlist --generate types --allowlist-type '{}' -o $@",
            crate::kmi::kernel_types::NO_MATCH
        )));
        assert!(!text.contains("--allowlist-var") && !text.contains("--allowlist-function"));
    }

    #[test]
    fn allowlisted_header_with_functions_only() {
        allowlisted_header_without_types(
            "int read_state(void);",
            "functions",
            "function",
            "read_state",
        );
    }

    #[test]
    fn allowlisted_header_with_data_only() {
        allowlisted_header_without_types("extern int state;", "vars", "var", "state");
    }

    fn allowlisted_header_without_types(header: &str, items: &str, kind: &str, symbol: &str) {
        let mut feature = feature(
            "[enable]\ntype = \"tristate\"\n",
            r#"
object = [{ name = "leaf", sources = ["main.rs"], when = "enable" }]
[rust]
bindgen = { header = "ffi/state.h", allowlist_file = ["ffi/state.h"] }
"#,
            "enable = true\n",
        );
        let bindgen = feature
            .build
            .rust
            .as_mut()
            .unwrap()
            .bindgen
            .as_mut()
            .unwrap();
        bindgen.file_names.scan(header);
        assert!(bindgen.file_names.types.is_empty());
        let text = feature.kbuild().unwrap();
        assert!(
            text.contains(&format!(
                "--generate {items} --allowlist-{kind} '{symbol}' -o $@"
            )),
            "{text}"
        );
    }

    #[test]
    fn feature_bindgen_adds_header_and_glue_function_names_once() {
        let mut feature = feature(
            "[enable]\ntype = \"tristate\"\n",
            r#"
[rust.bindgen]
header = "ffi/state.h"
vars = ["cpu_slots"]
functions = ["read_state"]
allowlist_file = ["ffi/*.h"]
[[object]]
name = "mixed"
sources = ["other.c", "leaf.rs"]
when = "enable"
glue = true
"#,
            "enable = true\n",
        );
        // Data and native functions are Rust's; callbacks and trace bridges
        // are C functions that Rust calls.
        use super::super::objects::{DataDeclarationExt, DerivedEntryExt};
        let data = |text| super::super::objects::GlueEntry::Declared {
            data: super::super::objects::DataDeclaration::parse(text).unwrap(),
            export: None,
        };
        let entries = vec![
            data("unsigned int cpu_slots[2]"),
            data("u64 stamp __read_mostly"),
            super::super::objects::GlueEntry::Native {
                prototype: "void read_state(int cpu)".into(),
            },
            super::super::objects::GlueEntry::Callback {
                prototype: "void state_cb(int cpu)".into(),
                target: "state_cb_rust".into(),
                args: None,
            },
            super::super::objects::GlueEntry::Trace {
                event: "state_changed".into(),
                prototype: "void rust_do_trace_state_changed(int cpu, int value)".into(),
            },
        ];
        feature.build.object[0].get_mut().derived_glue = Some(super::super::objects::ObjectGlue {
            entries: entries
                .into_iter()
                .map(super::super::objects::DerivedEntry::bare)
                .collect(),
            helpers: Vec::new(),
        });
        let bindgen = feature
            .build
            .rust
            .as_mut()
            .and_then(|rust| rust.bindgen.as_mut())
            .unwrap();
        bindgen.file_names = super::super::bindgen_names::HeaderNames {
            types: vec!["state".into()],
            vars: vec!["limit".into()],
            functions: vec!["install_state".into()],
        };
        let text = feature.kbuild().unwrap();
        assert!(text.contains(concat!(
            "--allowlist-type 'state' --allowlist-var 'cpu_slots|limit' ",
            "--allowlist-function 'read_state|install_state|state_cb|rust_do_trace_state_changed'"
        )));
        assert!(text.contains("$(BINDGEN) $(src)/ffi/state.h --use-core"));
        assert!(text.contains("$(obj)/ffi/ffi_bindings_generated.rs: $(src)/ffi/state.h FORCE\n"));

        // Helpers join the functions, and bindgen reads the generated input
        // that declares them; nothing else changes.
        feature.build.object[0]
            .get_mut()
            .derived_glue
            .as_mut()
            .unwrap()
            .helpers = ["h_one", "h_two"]
            .map(|name| super::super::objects::Helper {
                name: name.into(),
                prototype: format!("int {name}(int a)"),
                header: "ffi/helpers.h".into(),
            })
            .into();
        let helpers = feature.kbuild().unwrap();
        assert!(helpers.contains(
            "--allowlist-function 'read_state|install_state|h_one|h_two|state_cb|rust_do_trace_state_changed'"
        ));
        assert!(helpers.contains("$(BINDGEN) $(src)/lunar_bindgen.gen.h --use-core"));
        assert!(
            helpers.contains(
                "$(obj)/ffi/ffi_bindings_generated.rs: $(src)/lunar_bindgen.gen.h FORCE\n"
            )
        );
        assert_eq!(
            helpers
                .replace("lunar_bindgen.gen.h", "ffi/state.h")
                .replace("|h_one|h_two|", "|"),
            text
        );
    }

    #[test]
    fn titles_and_string_defaults_are_escaped() {
        assert_eq!(
            kconfig(
                "[s]\ntype = \"string\"\ntitle = 'say \"hi\" \\ bye'\ndefault = 'C:\\x \"q\"'\n"
            ),
            "config LUNAR_A_B_S\n\tstring \"say \\\"hi\\\" \\\\ bye\"\n\tdefault \"C:\\\\x \\\"q\\\"\"\n"
        );
    }

    #[test]
    fn help_is_indented_and_trimmed() {
        assert_eq!(
            help_block("\n\nfirst line  \n\nsecond\n\n"),
            "\thelp\n\t  first line\n\n\t  second\n"
        );
        assert_eq!(help_block("\n \n"), "");
        assert_eq!(
            kconfig(
                "[enable]\ntype = \"bool\"\ntitle = \"T\"\ndescription = \"\"\"\nOne.\n\"\"\"\n"
            ),
            "config LUNAR_A_B\n\tbool \"T\"\n\thelp\n\t  One.\n"
        );
    }

    #[test]
    fn enums_have_three_parts() {
        let text = kconfig(
            "[enable]\ntype = \"bool\"\n[comp]\ntype = \"enum\"\ntitle = \"Comp\"\ndefault = \"lz4\"\ndescription = \"Pick.\"\nvalues = { \"lzo-rle\" = { depends = { all = [\"CRYPTO_LZO\"] } }, lz4 = { title = \"LZ4\" } }\n",
        );
        assert_eq!(
            text,
            "config LUNAR_A_B\n\tbool\n\nchoice\n\tprompt \"Comp\"\n\tdefault LUNAR_A_B_COMP_LZ4\n\tdepends on LUNAR_A_B\n\thelp\n\t  Pick.\n\nconfig LUNAR_A_B_COMP_LZORLE\n\tbool \"lzo-rle\"\n\tdepends on CRYPTO_LZO\n\nconfig LUNAR_A_B_COMP_LZ4\n\tbool \"LZ4\"\n\nendchoice\n\nconfig LUNAR_A_B_COMP\n\tstring\n\tdepends on LUNAR_A_B\n\tdefault \"lzo-rle\" if LUNAR_A_B_COMP_LZORLE\n\tdefault \"lz4\" if LUNAR_A_B_COMP_LZ4\n"
        );
    }

    #[test]
    fn default_lists_group_conditions_with_parentheses() {
        let text = kconfig(
            "[x]\ntype = \"bool\"\n[enable]\ntype = \"tristate\"\ndefault = [\n  { value = \"m\", if = { all = [\"A\", \"x\"], any = [\"B\", \"C\"], not = [\"D\", \"E=y\"], expr = \"F || G\" } },\n  { value = \"y\", if = { any = [\"B\", \"C\"] } },\n  { value = \"n\" },\n]\n",
        );
        assert!(
            text.contains(
                "\tdefault m if A && LUNAR_A_B_X && (B || C) && !D && E != y && (F || G)\n\tdefault y if B || C\n\tdefault n\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn def_bool_style_defaults_and_depends_lines() {
        let text = kconfig(
            "[enable]\ntype = \"bool\"\n[lzo]\ntype = \"bool\"\ndefault = [{ value = true, if = { all = [\"enable\", \"CRYPTO_LZO\"] } }]\nselect = { force = [\"LZO\"], suggest = [\"enable\"] }\n[n]\ntype = \"int\"\ntitle = \"N\"\ndefault = 8\nrange = [4, 16]\ndepends = { all = [\"enable\"], any = [\"A\", \"B\"], not = [\"ZRAM=y\", \"C\"], expr = \"(D || E) && !F\" }\n[h]\ntype = \"hex\"\ndefault = \"0x10\"\nrange = [\"0x0\", \"0xff\"]\n",
        );
        assert!(
            text.contains("config LUNAR_A_B_LZO\n\tbool\n\tdefault y if LUNAR_A_B && CRYPTO_LZO\n\tdepends on LUNAR_A_B\n\tselect LZO\n\timply LUNAR_A_B\n"),
            "{text}"
        );
        assert!(
            text.contains("config LUNAR_A_B_N\n\tint \"N\"\n\tdefault 8\n\trange 4 16\n\tdepends on LUNAR_A_B\n\tdepends on A || B\n\tdepends on ZRAM != y && !C\n\tdepends on (D || E) && !F\n"),
            "{text}"
        );
        assert!(
            text.contains("config LUNAR_A_B_H\n\thex\n\tdefault 0x10\n\trange 0x0 0xff\n"),
            "{text}"
        );
    }

    const ALL_TYPES: &str = "[enable]\ntype = \"tristate\"\n[b]\ntype = \"bool\"\n[off]\ntype = \"bool\"\n[s]\ntype = \"string\"\n[i]\ntype = \"int\"\n[h]\ntype = \"hex\"\n[e]\ntype = \"enum\"\ntitle = \"E\"\ndefault = \"x\"\nvalues = { x = {}, \"y-1\" = {} }\n[t]\ntype = \"tristate\"\n";
    const ALL_PRESET: &str = "h = \"0x1f\"\nenable = true\nb = true\noff = false\ns = 'a \"q\"'\ni = 42\ne = \"y-1\"\nt = false\nZRAM = \"m\"\nNR = \"3\"\n";

    #[test]
    fn preset_lines_follow_the_written_order() {
        let f = feature(ALL_TYPES, "", ALL_PRESET);
        assert_eq!(
            f.fragment_lines().unwrap(),
            [
                "CONFIG_LUNAR_A_B_H=0x1f",
                "CONFIG_LUNAR_A_B=y",
                "CONFIG_LUNAR_A_B_B=y",
                "CONFIG_LUNAR_A_B_OFF=n",
                "CONFIG_LUNAR_A_B_S=\"a \\\"q\\\"\"",
                "CONFIG_LUNAR_A_B_I=42",
                "CONFIG_LUNAR_A_B_E_Y1=y",
                "CONFIG_LUNAR_A_B_T=n",
                "CONFIG_ZRAM=m",
                "CONFIG_NR=3",
            ]
        );
    }

    #[test]
    fn module_args_follow_the_spec() {
        let f = feature(ALL_TYPES, "", ALL_PRESET);
        assert_eq!(
            f.module_args().unwrap(),
            [
                "CONFIG_LUNAR_A_B_H=0x1f",
                "CONFIG_LUNAR_A_B=m",
                "CONFIG_LUNAR_A_B_B=y",
                "CONFIG_LUNAR_A_B_S=a \"q\"",
                "CONFIG_LUNAR_A_B_I=42",
                "CONFIG_LUNAR_A_B_E_Y1=y",
            ]
        );
        let m = feature(ALL_TYPES, "", "enable = \"m\"\n");
        assert_eq!(m.module_args().unwrap(), ["CONFIG_LUNAR_A_B=m"]);
    }

    const BUILD: &str = "[flags]\ninclude_dirs = [\"mm\"]\nlocal_include_dirs = [\"include\"]\ncflags = [\"-DX\"]\n[[object]]\nname = \"one\"\nsources = [\"one.c\"]\nwhen = \"enable\"\n[[object]]\nname = \"two\"\nsources = [\"a.c\", \"b.c\"]\nwhen = \"enable\"\nmodinfo_into = \"b.c\"\ncflags = [\"-O2\"]\n[[object.part]]\nsources = [\"p/q.c\", \"r.S\"]\nwhen = \"b\"\ncflags = [\"-O3\"]\n[[subdir]]\npath = \"sub\"\nwhen = \"b\"\n";
    const EXTRA: &str = "[flags]\ngenerated = [\"g.S\"]\nkbuild_extra = \"\"\"\n# c\nAFLAGS_g.o := -DX=$(src)\n\"\"\"\n[[object]]\nname = \"g\"\nsources = [\"g.S\"]\nwhen = \"enable\"\nmodinfo = \"none\"\n";

    #[test]
    fn kbuild_builtin_module_and_modinfo() {
        let mut f = feature(ALL_TYPES, BUILD, "enable = true\n");
        let body = "ccflags-y += -I$(srctree)/mm -I$(src)/include -DX\nobj-$(CONFIG_LUNAR_A_B) += one.o\nobj-$(CONFIG_LUNAR_A_B) += two.o\ntwo-y := a.o b.o\nCFLAGS_a.o += -O2\nCFLAGS_b.o += -O2\ntwo-$(CONFIG_LUNAR_A_B_B) += p/q.o r.o\nCFLAGS_p/q.o += -O2 -O3\nCFLAGS_r.o += -O2 -O3\nobj-$(CONFIG_LUNAR_A_B_B) += sub/\n";
        let header = "# SPDX-License-Identifier: GPL-2.0\n# @generated by lunar. Do not edit; run \"lunar build\" to regenerate.\n";
        assert_eq!(f.kbuild().unwrap(), format!("{header}{body}"));
        assert_eq!(
            f.module_kbuild("-DV=1").unwrap(),
            format!("{header}ccflags-y += -DV=1\n{body}")
        );
        assert!(f.modinfo_appends().unwrap().is_empty());
        let names = |f: &V2Feature, module| -> Vec<String> {
            f.files(module, "")
                .unwrap()
                .into_iter()
                .map(|(n, _)| n)
                .collect()
        };
        assert_eq!(names(&f, false), ["Kconfig", "Kbuild"]);
        assert_eq!(names(&f, true), ["Kbuild"]);

        // The modinfo block is appended to the sources; the Kbuild and the
        // file list stay the same. Object two states all three lines in its
        // sources and gets only the tags.
        f.generate_modinfo = true;
        let stated = |value: &str| {
            Some(super::super::modinfo::Stated {
                value: Some(value.to_string()),
                file: "b.c".to_string(),
                line: 1,
            })
        };
        f.build.object[1].get_mut().stated = super::super::modinfo::StatedModinfo {
            license: stated("GPL"),
            authors: Some(super::super::modinfo::Stated {
                value: None,
                file: "b.c".to_string(),
                line: 2,
            }),
            description: stated("d"),
            name: None,
        };
        assert_eq!(f.kbuild().unwrap(), format!("{header}{body}"));
        assert_eq!(names(&f, false), ["Kconfig", "Kbuild"]);
        let head = "\n/* @generated by lunar. Do not edit; run \"lunar build\" to regenerate. */\n#include <linux/module.h>\n";
        let tags = "MODULE_INFO(feature, \"a/b\");\nMODULE_INFO(origin, \"reverse/xiaomi\");\n";
        assert_eq!(
            f.modinfo_appends().unwrap(),
            [
                (
                    "one.c".to_string(),
                    format!(
                        "{head}MODULE_DESCRIPTION(\"Test feature\");\nMODULE_AUTHOR(\"A <a@example.com>\");\nMODULE_AUTHOR(\"B\");\nMODULE_LICENSE(\"Dual BSD/GPL\");\n{tags}"
                    )
                ),
                ("b.c".to_string(), format!("{head}{tags}")),
            ]
        );
        // A license stated alone leaves the description and the authors to
        // the manifest.
        f.build.object[0].get_mut().stated.license = stated("GPL v2");
        assert_eq!(
            f.modinfo_appends().unwrap()[0].1,
            format!(
                "{head}MODULE_DESCRIPTION(\"Test feature\");\nMODULE_AUTHOR(\"A <a@example.com>\");\nMODULE_AUTHOR(\"B\");\n{tags}"
            )
        );
        // Without a license from the manifest or the headers, a C object
        // that states none cannot be generated.
        f.build.object[0].get_mut().stated.license = None;
        f.manifest.license = None;
        assert!(
            f.modinfo_appends()
                .unwrap_err()
                .contains("state no MODULE_LICENSE")
        );
        f.manifest.derived_spdx = Some("GPL-2.0-only".to_string());
        assert!(
            f.modinfo_appends().unwrap()[0]
                .1
                .contains("MODULE_LICENSE(\"GPL\");\n")
        );
        // Original code that names no vendor is its feature's vendor's.
        f.manifest.origin.kind = OriginKind::Original;
        f.manifest.origin.vendor = None;
        f.vendor = "acme-tools".to_string();
        assert!(
            f.modinfo_appends().unwrap()[0]
                .1
                .ends_with("MODULE_INFO(origin, \"original/acme-tools\");\n")
        );
        let mut s_into = feature(
            ALL_TYPES,
            "[[object]]\nname = \"s\"\nsources = [\"s.S\"]\nwhen = \"enable\"\n",
            "",
        );
        s_into.generate_modinfo = true;
        assert!(
            s_into
                .modinfo_appends()
                .unwrap_err()
                .contains("not a .c source")
        );
    }

    #[test]
    fn object_flags_apply_to_part_sources() {
        let f = feature(
            ALL_TYPES,
            "[[object]]\nname = \"z\"\nsources = [\"a.c\"]\nwhen = \"enable\"\ncflags = [\"-O2\"]\nlocal_include_dirs = [\"inc\"]\n[[object.part]]\nsources = [\"p.c\", \"q.c\"]\nwhen = \"b\"\ncflags = [\"-O3\"]\n[[object.part]]\nsources = [\"r.c\"]\nwhen = \"b\"\n",
            "",
        );
        assert!(f.kbuild().unwrap().ends_with(
            "z-y := a.o\nCFLAGS_a.o += -I$(src)/inc -O2\nz-$(CONFIG_LUNAR_A_B_B) += p.o q.o\nCFLAGS_p.o += -I$(src)/inc -O2 -O3\nCFLAGS_q.o += -I$(src)/inc -O2 -O3\nz-$(CONFIG_LUNAR_A_B_B) += r.o\nCFLAGS_r.o += -I$(src)/inc -O2\n"
        ));
    }

    #[test]
    fn kbuild_extra_comes_last_and_generated_sources_build() {
        let mut f = feature(ALL_TYPES, EXTRA, "");
        f.generate_modinfo = true;
        assert!(
            f.kbuild()
                .unwrap()
                .ends_with("\nobj-$(CONFIG_LUNAR_A_B) += g.o\n# c\nAFLAGS_g.o := -DX=$(src)\n")
        );
        assert!(f.modinfo_appends().unwrap().is_empty());
    }

    #[test]
    fn rust_objects_render_like_c_and_own_their_modinfo() {
        let mut f = feature(
            "[enable]\ntype = \"tristate\"\n[b]\ntype = \"bool\"\n",
            "[flags]\ncflags = [\"-DX\"]\n[[object]]\nname = \"one\"\nsources = [\"one.rs\"]\nwhen = \"enable\"\n[[object]]\nname = \"two\"\nsources = [\"main.rs\", \"shim.c\"]\nwhen = \"enable\"\n[[object]]\nname = \"three\"\nsources = [\"base.c\"]\nwhen = \"enable\"\n[[object.part]]\nsources = [\"part.rs\"]\nwhen = \"b\"\n",
            "",
        );
        let body = "ccflags-y += -DX\nrustflags-y += --extern lunar --extern lunar_core\nobj-$(CONFIG_LUNAR_A_B) += one.o\nobj-$(CONFIG_LUNAR_A_B) += two.o\ntwo-y := main.o shim.o\nobj-$(CONFIG_LUNAR_A_B) += three.o\nthree-y := base.o\nthree-$(CONFIG_LUNAR_A_B_B) += part.o\n";
        assert_eq!(
            f.kbuild().unwrap(),
            format!("{}{body}", V2Feature::kbuild_header())
        );
        assert_eq!(
            f.module_kbuild("-DVERSION").unwrap(),
            format!(
                "{}ccflags-y += -DVERSION\n{body}",
                V2Feature::kbuild_header()
            )
        );
        f.generate_modinfo = true;
        assert!(f.modinfo_appends().unwrap().is_empty());
    }

    #[test]
    fn branch_guards_enclose_objects_parts_and_their_flags() {
        let f = feature(
            "[enable]\ntype = \"bool\"\n[b]\ntype = \"bool\"\n",
            "[[object]]\nname = \"v6.18/helpers\"\nsources = [\"v6.18/helpers.c\"]\nwhen = \"enable\"\nbranches = [\"android17-6.18\"]\nmodinfo = \"none\"\ncflags = [\"-O2\"]\n[[object]]\nname = \"multi\"\nsources = [\"a.c\"]\nwhen = \"enable\"\nbranches = [\"android16-6.12\", \"android17-6.18\"]\ncflags = [\"-O3\"]\n[[object.part]]\nsources = [\"b.c\"]\nwhen = \"b\"\nbranches = [\"android17-6.18\"]\nlocal_include_dirs = [\"inc\"]\n",
            "",
        );
        assert_eq!(
            f.kbuild().unwrap(),
            format!(
                "{}{}",
                V2Feature::kbuild_header(),
                "ifeq ($(VERSION).$(PATCHLEVEL),6.18)\nobj-$(CONFIG_LUNAR_A_B) += v6.18/helpers.o\nCFLAGS_v6.18/helpers.o += -O2\nendif\nifneq ($(filter 6.12 6.18,$(VERSION).$(PATCHLEVEL)),)\nobj-$(CONFIG_LUNAR_A_B) += multi.o\nmulti-y := a.o\nCFLAGS_a.o += -O3\nifeq ($(VERSION).$(PATCHLEVEL),6.18)\nmulti-$(CONFIG_LUNAR_A_B_B) += b.o\nCFLAGS_b.o += -O3 -I$(src)/inc\nendif\nendif\n"
            )
        );
    }

    #[test]
    fn prefix_commands_are_unique_even_when_sanitized_names_collide() {
        let f = feature(
            "[enable]\ntype = \"bool\"\n",
            "[[object]]\nname = \"a/b\"\nsources = [\"a/b.c\"]\nwhen = \"enable\"\nbranches = [\"android17-6.18\"]\nsymbol_prefix = \"test_\"\n[[object]]\nname = \"a_b\"\nsources = [\"a_b.c\"]\nwhen = \"enable\"\nsymbol_prefix = \"test_\"\n",
            "",
        );
        let kbuild = f.kbuild().unwrap();
        assert!(kbuild.contains("quiet_cmd_lunar_prefix_0_a_b = CHECK   $<"));
        assert!(kbuild.contains("quiet_cmd_lunar_prefix_1_a_b = CHECK   $<"));
        assert!(kbuild.contains("$(call if_changed,lunar_prefix_0_a_b)\nendif\nobj-"));
        assert!(kbuild.contains("$(obj)/a/b.prefix-ok: $(obj)/a/b.o FORCE"));
    }

    /// A contributor `id` with the options enable and extra, whose symbols
    /// are derived from `id`.
    fn contributor(id: &str, build: &str) -> V2Feature {
        let config = "[enable]\ntype = \"tristate\"\n[extra]\ntype = \"tristate\"\n";
        V2Feature {
            id: id.to_string(),
            options: Options::parse(id, config).unwrap(),
            ..feature(config, build, "")
        }
    }

    #[test]
    fn manifests_and_build_files_take_requires_and_contribute_host() {
        let m = Manifest::parse(&format!("{MANIFEST}[relations]\nrequires = [\"a/b\"]\n")).unwrap();
        assert_eq!(m.relations.requires, ["a/b"]);
        let b = BuildSpec::parse(
            "contribute = [{ branches = [\"android16-6.12\"], cflags = [\"-O2\"], host = \"a/b\", local_include_dirs = [\"inc\"], object = \"o\", sources = [\"x.c\"], when = \"enable\" }]\n",
        )
        .unwrap();
        assert_eq!(b.host(), Some("a/b"));
        let entry = b.contribute[0].get_ref();
        assert_eq!(
            (entry.object.as_str(), entry.sources.as_slice()),
            ("o", ["x.c".to_string()].as_slice())
        );
        assert_eq!(entry.local_include_dirs, ["inc"]);
        let err = BuildSpec::parse(
            "contribute = [{ host = \"a/b\", object = \"o\", part = [], sources = [\"x.c\"], when = \"enable\" }]\n",
        )
        .unwrap_err();
        assert!(err.0.contains("unknown field `part`"), "{}", err.0);
        assert!(BuildSpec::parse(
            "contribute = [{ host = [\"a/b\"], object = \"o\", sources = [\"x.c\"], when = \"enable\" }]\n",
        ).is_err());
    }

    #[test]
    fn a_rust_contribution_lists_its_glue_unit_and_staged_root() {
        let build =
            "[[object]]\nname = \"host\"\nsources = [\"main.rs\", \"a.c\"]\nwhen = \"enable\"\n";
        let mut host = feature("[enable]\ntype = \"tristate\"\n", build, "");
        host.build.stage_rust_roots();
        let plain_builtin = host.kbuild().unwrap();
        let plain_module = host.module_kbuild("-DX").unwrap();
        let mut qos = contributor(
            "oems/acme/qos",
            "[flags]\ninclude_dirs = [\"kernel/sched\"]\ncflags = [\"-DOEM\"]\n\n[[contribute]]\nhost = \"a/b\"\nobject = \"host\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\nglue = true\nbranches = [\"android16-6.12\"]\n",
        );
        assert!(qos.build.contributed_rust().unwrap().glue);
        // As written (vendor render --with): the staged root, no glue unit,
        // and no CFLAGS_ for rustc.
        host.contributors = vec![Arc::new(qos.clone())];
        let lines = "# contribution of oems/acme/qos\nifeq ($(VERSION).$(PATCHLEVEL),6.12)\nhost-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_QOS)) += contrib/oems/acme/qos/qos_main.o\nendif\n";
        let expected = |plain: &str, lines: &str| {
            plain.replacen(
                "host-y := host_main.o a.o\n",
                &format!("host-y := host_main.o a.o\n{lines}"),
                1,
            )
        };
        assert!(plain_builtin.contains("host-y := host_main.o a.o\n"));
        assert_eq!(host.kbuild().unwrap(), expected(&plain_builtin, lines));
        // Staged: the glue unit after the root, where the generate stage
        // puts the unit of a Rust object, with the C arguments.
        qos.build.contribute[0].get_mut().sources =
            vec!["qos_main.rs".to_string(), "qos_glue.gen.c".to_string()];
        host.contributors = vec![Arc::new(qos)];
        let lines = "# contribution of oems/acme/qos\nifeq ($(VERSION).$(PATCHLEVEL),6.12)\nhost-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_QOS)) += contrib/oems/acme/qos/qos_main.o contrib/oems/acme/qos/qos_glue.gen.o\nCFLAGS_contrib/oems/acme/qos/qos_glue.gen.o += -I$(src) -I$(srctree)/kernel/sched -DOEM\nendif\n";
        assert_eq!(host.kbuild().unwrap(), expected(&plain_builtin, lines));
        assert_eq!(
            host.module_kbuild("-DX").unwrap(),
            expected(&plain_module, lines)
        );
    }

    #[test]
    fn contributions_follow_the_parts_in_both_forms() {
        let build = "[[object]]\nname = \"host\"\nsources = [\"a.c\"]\nwhen = \"enable\"\nbranches = [\"android16-6.12\"]\nsymbol_prefix = \"h_\"\n";
        let mut host = feature("[enable]\ntype = \"tristate\"\n", build, "");
        let plain_builtin = host.kbuild().unwrap();
        let plain_module = host.module_kbuild("-DX").unwrap();
        host.contributors = vec![Arc::new(contributor(
            "oems/acme/a/b",
            "[flags]\ninclude_dirs = [\"kernel/sched\"]\nlocal_include_dirs = [\"inc\"]\ncflags = [\"-DOEM\"]\n\n[[contribute]]\nhost = \"a/b\"\nobject = \"host\"\nsources = [\"x.c\", \"y.S\"]\nwhen = \"enable\"\n[[contribute]]\nobject = \"host\"\nsources = [\"z.c\"]\nwhen = \"extra\"\nbranches = [\"android16-6.12\"]\ncflags = [\"-O2\"]\nhost = \"a/b\"\nlocal_include_dirs = [\"z/\"]\n[[contribute]]\nhost = \"a/b\"\nobject = \"other\"\nsources = [\"w.c\"]\nwhen = \"enable\"\n",
        ))];
        let lines = "# contribution of oems/acme/a/b\nhost-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_A_B)) += contrib/oems/acme/a/b/x.o contrib/oems/acme/a/b/y.o\nCFLAGS_contrib/oems/acme/a/b/x.o += -I$(src) -I$(srctree)/kernel/sched -I$(src)/contrib/oems/acme/a/b/inc -DOEM\nAFLAGS_contrib/oems/acme/a/b/y.o += -I$(src) -I$(srctree)/kernel/sched -I$(src)/contrib/oems/acme/a/b/inc -DOEM\n# contribution of oems/acme/a/b\nifeq ($(VERSION).$(PATCHLEVEL),6.12)\nhost-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_A_B_EXTRA)) += contrib/oems/acme/a/b/z.o\nCFLAGS_contrib/oems/acme/a/b/z.o += -I$(src) -I$(srctree)/kernel/sched -I$(src)/contrib/oems/acme/a/b/inc -I$(src)/contrib/oems/acme/a/b/z -DOEM -O2\nendif\n";
        let expected = |plain: &str| {
            // After the object's lines and before its symbol_prefix block,
            // inside the object's branch guard.
            plain.replacen("host-y := a.o\n", &format!("host-y := a.o\n{lines}"), 1)
        };
        assert!(plain_builtin.contains("host-y := a.o\nalways-"));
        assert_eq!(host.kbuild().unwrap(), expected(&plain_builtin));
        assert_eq!(host.module_kbuild("-DX").unwrap(), expected(&plain_module));

        let mut single = feature(
            "[enable]\ntype = \"tristate\"\n",
            "[[object]]\nname = \"host\"\nsources = [\"host.c\"]\nwhen = \"enable\"\n",
            "",
        );
        single.contributors = host.contributors.clone();
        assert!(single.kbuild().unwrap_err().contains("single-file object"));
    }

    #[test]
    fn selects_are_added_once() {
        let mut f = feature(
            "[enable]\ntype = \"bool\"\nselect = { force = [\"X_OEM_HOOKS\", \"extra\"] }\n[extra]\ntype = \"bool\"\n",
            "",
            "",
        );
        f.add_selects(&[
            "X_OEM_HOOKS".to_string(),
            "LUNAR_A_B_EXTRA".to_string(),
            "Y_OEM_HOOKS".to_string(),
            "Y_OEM_HOOKS".to_string(),
        ]);
        assert_eq!(
            f.options
                .get("enable")
                .unwrap()
                .spec
                .select
                .as_ref()
                .unwrap()
                .force,
            ["X_OEM_HOOKS", "extra", "Y_OEM_HOOKS"]
        );
        assert_eq!(
            f.enable_selects(),
            ["X_OEM_HOOKS", "LUNAR_A_B_EXTRA", "Y_OEM_HOOKS"]
        );
        let mut g = feature("[enable]\ntype = \"bool\"\n", "", "");
        g.add_selects(&["Z_OEM_HOOKS".to_string()]);
        assert!(g.kconfig().unwrap().contains("\tselect Z_OEM_HOOKS\n"));
    }

    #[test]
    fn contributed_host_includes_use_the_entry_branch_and_option() {
        let mut host = feature(
            "[enable]\ntype = \"tristate\"\n",
            "[[object]]\nname = \"host\"\nsources = [\"a.c\"]\nwhen = \"enable\"\n",
            "",
        );
        host.contributors = vec![Arc::new(contributor(
            "oems/acme/a/b",
            "[[contribute]]\nbranches = [\"android16-6.12\"]\nhost = \"a/b\"\nhost_include_dirs = [\"api/\"]\nobject = \"host\"\nsources = [\"x.c\"]\nwhen = \"extra\"\n",
        ))];
        for kbuild in [host.kbuild().unwrap(), host.module_kbuild("-DX").unwrap()] {
            assert!(kbuild.contains(concat!(
                "ifeq ($(VERSION).$(PATCHLEVEL),6.12)\n",
                "host-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_A_B_EXTRA)) += contrib/oems/acme/a/b/x.o\n",
                "ccflags-$(subst m,y,$(CONFIG_LUNAR_OEMS_ACME_A_B_EXTRA)) += -I$(src) -I$(src)/contrib/oems/acme/a/b/api\n",
                "CFLAGS_contrib/oems/acme/a/b/x.o += -I$(src)\nendif\n",
            )));
        }
    }

    #[test]
    fn module_hosts_define_the_bool_options_contributors_select() {
        let build = "[[object]]\nname = \"host\"\nsources = [\"a.c\"]\nwhen = \"enable\"\n";
        let mut host = feature(
            "[enable]\ntype = \"tristate\"\n[oem_hooks]\ntype = \"bool\"\n[tri]\ntype = \"tristate\"\n",
            build,
            "",
        );
        let selecting = |id: &str| {
            let mut c = contributor(id, "");
            c.add_selects(&[
                "LUNAR_A_B_OEM_HOOKS".to_string(),
                "LUNAR_A_B_TRI".to_string(),
            ]);
            Arc::new(c)
        };
        host.contributors = vec![selecting("oems/x/one"), selecting("oems/x/two")];
        let define = "ccflags-$(CONFIG_LUNAR_A_B_OEM_HOOKS) += -DCONFIG_LUNAR_A_B_OEM_HOOKS=1\nrustflags-$(CONFIG_LUNAR_A_B_OEM_HOOKS) += --cfg CONFIG_LUNAR_A_B_OEM_HOOKS\n";
        let module = host.module_kbuild("-DX").unwrap();
        assert!(
            module.contains(&format!("ccflags-y += -DX\n{define}obj-")),
            "{module}"
        );
        assert_eq!(module.matches("-DCONFIG_").count(), 1, "{module}");
        assert_eq!(module.matches("--cfg CONFIG_").count(), 1, "{module}");
        assert!(!host.kbuild().unwrap().contains("-DCONFIG_"));
        assert!(!host.kbuild().unwrap().contains("--cfg CONFIG_"));
    }
}
