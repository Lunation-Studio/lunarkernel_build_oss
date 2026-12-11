// SPDX-License-Identifier: Apache-2.0
//! What lunar reads itself in the objects of a build when the runtime
//! provider's plugin does not read them: the object format of every
//! object of a built unit, and the markers of the runtime's ABI
//! (`[inspect] markers` of the plugin's lock row) in the objects of a unit
//! outside the runtime's scope, and in every object and the image of a
//! build in which the plugin does not run.
//!
//! A section marker names a section whole; a symbol marker is a prefix of
//! the name of a symbol the file defines. A plain C object and an image
//! built without the runtime have none.

use anyhow::{Context, Result, bail};
use object::{Object, ObjectSection, ObjectSymbol};

use crate::plugin::inspect_table::ObjectMarkers;

/// Checks that `data`, the object at `path` in the build, is a
/// little-endian 64-bit arm64 ELF file: the objects of a build that lunar
/// and the plugin read are no other.
pub fn object_format(path: &str, data: &[u8]) -> Result<()> {
    let file = object::File::parse(data)
        .context("kCFI inventory requires native ELF")
        .with_context(|| path.to_string())?;
    if file.format() != object::BinaryFormat::Elf
        || file.architecture() != object::Architecture::Aarch64
        || !file.is_little_endian()
        || !file.is_64()
    {
        bail!("{path}: kCFI inventory requires little-endian arm64");
    }
    Ok(())
}

/// The names of the symbols that `file` defines with one of `prefixes`,
/// sorted, each once: every symbol that is not undefined, labels and
/// linker-script symbols (`STT_NOTYPE`, size 0, absolute) included, but no
/// section or file symbol; with `objects_only`, only definitions of a
/// function or a data object.
fn defined_with<'a>(
    file: &'a object::File<'a>,
    prefixes: &[String],
    objects_only: bool,
) -> Vec<String> {
    let mut found: Vec<String> = file
        .symbols()
        .filter(|s| {
            if objects_only {
                s.is_definition()
            } else {
                !s.is_undefined()
                    && !matches!(
                        s.kind(),
                        object::SymbolKind::Section | object::SymbolKind::File
                    )
            }
        })
        .filter_map(|s| s.name().ok())
        .filter(|name| prefixes.iter().any(|p| name.starts_with(p.as_str())))
        .map(str::to_string)
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The markers of `markers` that the object `data` holds: each section
/// with a marker's name (`section <name>`) and each defined symbol with a
/// marker's prefix (`symbol <name>`), in that order.
pub fn object_hits(path: &str, data: &[u8], markers: &ObjectMarkers) -> Result<Vec<String>> {
    let file = object::File::parse(data)
        .context("kCFI inventory requires native ELF")
        .with_context(|| path.to_string())?;
    let mut hits: Vec<String> = Vec::new();
    for section in file.sections() {
        if let Ok(name) = section.name()
            && markers.sections.iter().any(|m| m == name)
        {
            let hit = format!("section {name}");
            if !hits.contains(&hit) {
                hits.push(hit);
            }
        }
    }
    hits.extend(
        defined_with(&file, &markers.symbols, false)
            .into_iter()
            .map(|name| format!("symbol {name}")),
    );
    Ok(hits)
}

/// The markers that the image `data` holds: each section with a name of
/// `sections` (`section <name>`, such as an orphan output section of a
/// list the runtime's patch keeps in `.rodata`) and each defined symbol
/// with one of the prefixes `symbols` (`symbol <name>`), in that order.
pub fn image_hits(data: &[u8], sections: &[String], symbols: &[String]) -> Result<Vec<String>> {
    let file = object::File::parse(data).context("cannot read vmlinux as an ELF file")?;
    let mut hits: Vec<String> = Vec::new();
    for section in file.sections() {
        if let Ok(name) = section.name()
            && sections.iter().any(|m| m == name)
        {
            let hit = format!("section {name}");
            if !hits.contains(&hit) {
                hits.push(hit);
            }
        }
    }
    hits.extend(
        defined_with(&file, symbols, false)
            .into_iter()
            .map(|name| format!("symbol {name}")),
    );
    Ok(hits)
}

/// The defined symbols of the object `data` with one of `prefixes`, for
/// the selection of the objects whose DWARF text lunar prints; `None` when
/// it is not an object file at all. As the signature gate selected them
/// before, only definitions of a function or a data object count.
pub fn defined_symbols(data: &[u8], prefixes: &[String]) -> Option<Vec<String>> {
    let file = object::File::parse(data).ok()?;
    Some(defined_with(&file, prefixes, true))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use object::write::{Object as WriteObject, StandardSection, Symbol, SymbolSection};
    use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

    /// An arm64 object with `sections` (each with one byte) and the defined
    /// text symbols `defined` and the undefined symbols `undefined`.
    pub(crate) fn object_with(sections: &[&str], defined: &[&str], undefined: &[&str]) -> Vec<u8> {
        object_for(
            Architecture::Aarch64,
            Endianness::Little,
            sections,
            defined,
            undefined,
        )
    }

    pub(crate) fn object_for(
        arch: Architecture,
        endian: Endianness,
        sections: &[&str],
        defined: &[&str],
        undefined: &[&str],
    ) -> Vec<u8> {
        let mut obj = WriteObject::new(BinaryFormat::Elf, arch, endian);
        let text = obj.section_id(StandardSection::Text);
        obj.append_section_data(text, &[0; 16], 4);
        for name in sections {
            let id = obj.add_section(
                Vec::new(),
                name.as_bytes().to_vec(),
                object::SectionKind::ReadOnlyData,
            );
            obj.append_section_data(id, &[1], 1);
        }
        for (i, name) in defined.iter().enumerate() {
            obj.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value: i as u64,
                size: 1,
                kind: SymbolKind::Text,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Section(text),
                flags: SymbolFlags::None,
            });
        }
        for name in undefined {
            obj.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value: 0,
                size: 0,
                kind: SymbolKind::Text,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Undefined,
                flags: SymbolFlags::None,
            });
        }
        obj.write().unwrap()
    }

    /// An arm64 image or object with `sections` (each with one byte) and
    /// the symbols `labels` in `.rodata`, each `STT_NOTYPE` of size 0, as
    /// a linker script writes the boundaries of a section
    /// (`__start_<name> = .;`) and an assembler a label.
    pub(crate) fn image_with(sections: &[&str], labels: &[&str]) -> Vec<u8> {
        let mut obj =
            WriteObject::new(BinaryFormat::Elf, Architecture::Aarch64, Endianness::Little);
        for name in sections {
            let id = obj.add_section(
                Vec::new(),
                name.as_bytes().to_vec(),
                object::SectionKind::ReadOnlyData,
            );
            obj.append_section_data(id, &[1], 1);
        }
        let rodata = obj.section_id(StandardSection::ReadOnlyData);
        obj.append_section_data(rodata, &[0; 16], 8);
        for name in labels {
            obj.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value: 0,
                size: 0,
                kind: SymbolKind::Label,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Section(rodata),
                flags: SymbolFlags::None,
            });
        }
        obj.write().unwrap()
    }

    fn markers() -> ObjectMarkers {
        ObjectMarkers {
            sections: vec![
                ".rodata..lunar_kcfi".to_string(),
                ".rodata.lunar_slots".to_string(),
            ],
            symbols: vec!["lunar_rust_vh_".to_string(), "lunar_hook.".to_string()],
        }
    }

    #[test]
    fn markers_are_whole_section_names_and_prefixes_of_defined_symbols() {
        let data = object_with(
            &[".rodata..lunar_kcfi", ".rodata.lunar_slots_other"],
            &["lunar_rust_vh_probe_x", "plain"],
            &["lunar_hook.android_vh_x.y"],
        );
        assert_eq!(
            object_hits("a.o", &data, &markers()).unwrap(),
            [
                "section .rodata..lunar_kcfi",
                "symbol lunar_rust_vh_probe_x"
            ]
        );
        // A plain C object has none, nor does a plain image.
        let plain = object_with(
            &[".rodata.str1.1", ".data"],
            &["init_module", "helper"],
            &["printk"],
        );
        assert!(object_hits("c.o", &plain, &markers()).unwrap().is_empty());
        let image_sections = [".lunar_symbol_get_allow".to_string()];
        let image_symbols = [
            "__lunar_rs_".to_string(),
            "__start___lunar_symbol_get_allow".to_string(),
        ];
        assert!(
            image_hits(&plain, &image_sections, &image_symbols)
                .unwrap()
                .is_empty()
        );
        // The boundaries of a list are linker-script symbols, `STT_NOTYPE`
        // of size 0.
        let image = image_with(&[], &["__start___lunar_symbol_get_allow"]);
        assert_eq!(
            image_hits(&image, &image_sections, &image_symbols).unwrap(),
            ["symbol __start___lunar_symbol_get_allow"]
        );
        // An orphan output section of the list.
        let orphan = image_with(&[".lunar_symbol_get_allow"], &[]);
        assert_eq!(
            image_hits(&orphan, &image_sections, &image_symbols).unwrap(),
            ["section .lunar_symbol_get_allow"]
        );
    }

    #[test]
    fn labels_and_linker_symbols_are_markers_but_not_dwarf_objects() {
        let label = image_with(&[], &["lunar_hook.android_vh_x.y", "plain"]);
        assert_eq!(
            object_hits("a.o", &label, &markers()).unwrap(),
            ["symbol lunar_hook.android_vh_x.y"]
        );
        // The objects whose DWARF text lunar prints define a function or a
        // data object with the prefix, as before.
        assert_eq!(
            defined_symbols(&label, &["lunar_hook.".to_string()]).unwrap(),
            Vec::<String>::new()
        );
        let defined = object_with(&[], &["lunar_hook.android_vh_x.y"], &[]);
        assert_eq!(
            defined_symbols(&defined, &["lunar_hook.".to_string()]).unwrap(),
            ["lunar_hook.android_vh_x.y"]
        );
    }

    #[test]
    fn only_little_endian_arm64_elf_objects_pass() {
        assert!(object_format("a.o", &object_with(&[], &["f"], &[])).is_ok());
        let x86 = object_for(Architecture::X86_64, Endianness::Little, &[], &["f"], &[]);
        let err = object_format("out/lunar/x/a.o", &x86).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "out/lunar/x/a.o: kCFI inventory requires little-endian arm64"
        );
        let big = object_for(Architecture::Aarch64, Endianness::Big, &[], &["f"], &[]);
        assert!(object_format("a.o", &big).is_err());
        let err = object_format("out/lunar/x/b.o", b"not an object").unwrap_err();
        assert!(
            format!("{err:#}").starts_with("out/lunar/x/b.o: kCFI inventory requires native ELF"),
            "{err:#}"
        );
        assert!(object_hits("b.o", b"not an object", &markers()).is_err());
    }
}
