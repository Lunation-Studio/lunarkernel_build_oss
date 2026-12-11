// SPDX-License-Identifier: Apache-2.0
//! Compare native/C module-parameter descriptors from unstripped arm64 ELF objects.
use anyhow::{Context, Result, ensure};
use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget, SectionIndex};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Debug, PartialEq, Eq)]
struct Parameter {
    module: String,
    ops: String,
    perm: u16,
    level: i8,
    flags: u8,
    initial: Vec<u8>,
}
fn target(
    file: &object::File<'_>,
    section: SectionIndex,
    offset: u64,
) -> Result<(Option<SectionIndex>, u64, String)> {
    let section = file.section_by_index(section)?;
    if let Some((_, relocation)) = section.relocations().find(|(at, _)| *at == offset) {
        let (section, value, name) = match relocation.target() {
            RelocationTarget::Symbol(index) => {
                let symbol = file.symbol_by_index(index)?;
                (
                    symbol.section_index(),
                    symbol.address(),
                    symbol.name()?.to_string(),
                )
            }
            RelocationTarget::Section(index) => (Some(index), 0, String::new()),
            _ => anyhow::bail!("unsupported parameter relocation"),
        };
        return Ok((
            section,
            value.wrapping_add_signed(relocation.addend()),
            name,
        ));
    }
    let data = section.data()?;
    ensure!(
        data[offset as usize..offset as usize + 8] == [0; 8],
        "nonzero pointer without relocation"
    );
    Ok((None, 0, String::new()))
}
fn pointee(
    file: &object::File<'_>,
    target: (Option<SectionIndex>, u64, String),
) -> Result<Vec<u8>> {
    let (section, offset, _) = target;
    let section = file.section_by_index(section.context("missing pointee section")?)?;
    Ok(section.uncompressed_data()?[offset as usize..].to_vec())
}
fn cstr(data: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(data.split(|b| *b == 0).next().unwrap())?.to_string())
}
fn read(path: &Path, prefix: &str) -> Result<(BTreeMap<String, Parameter>, Vec<String>)> {
    let bytes = fs::read(path)?;
    let file = object::File::parse(bytes.as_slice())?;
    let sections: Vec<_> = file
        .sections()
        .filter(|s| s.name() == Ok("__param"))
        .collect();
    ensure!(!sections.is_empty(), "missing __param");
    let mut parameters = BTreeMap::new();
    // LLVM 22 keeps distinct same-named explicit sections until the final link.
    for section in sections {
        ensure!(
            section.align() == 8 && section.size() % 40 == 0,
            "C descriptor size/alignment"
        );
        ensure!(
            matches!(section.flags(), object::SectionFlags::Elf { sh_flags } if sh_flags & object::elf::SHF_WRITE as u64 == 0),
            "descriptor must be const on arm64"
        );
        for offset in (0..section.size()).step_by(40) {
            let full_name = cstr(&pointee(&file, target(&file, section.index(), offset)?)?)?;
            let name = full_name.strip_prefix(prefix).context("parameter prefix")?;
            ensure!(
                !name.contains('.'),
                "unexpected parameter prefix: {full_name}"
            );
            let name = name.to_string();
            let data = section.data()?;
            let at = offset as usize;
            let ops = target(&file, section.index(), offset + 16)?;
            let is_callback = name == "callback";
            let initial = if is_callback {
                let ops_data = pointee(&file, ops.clone())?;
                ensure!(ops_data[..4] == [0; 4], "callback ops flags");
                let free = target(&file, ops.0.unwrap(), ops.1 + 24)?;
                ensure!(
                    free.0.is_none() && free.2.is_empty(),
                    "callback free must be NULL"
                );
                let arg = target(&file, section.index(), offset + 32)?;
                ensure!(
                    arg.0.is_none() && arg.2.is_empty(),
                    "callback arg must be NULL"
                );
                vec![]
            } else {
                let arg = target(&file, section.index(), offset + 32)?;
                if name == "text" {
                    cstr(&pointee(&file, target(&file, arg.0.unwrap(), arg.1)?)?)?.into_bytes()
                } else {
                    let width = match name.as_str() {
                        "flag" => 1,
                        "signed_value" | "unsigned_value" => 4,
                        _ => 8,
                    };
                    pointee(&file, arg)?[..width].to_vec()
                }
            };
            let value = Parameter {
                module: target(&file, section.index(), offset + 8)?.2,
                ops: if is_callback {
                    "callback".into()
                } else {
                    ops.2
                },
                perm: u16::from_le_bytes(data[at + 24..at + 26].try_into()?),
                level: data[at + 26] as i8,
                flags: data[at + 27],
                initial,
            };
            ensure!(
                parameters.insert(name, value).is_none(),
                "duplicate parameter"
            );
        }
    }
    let mut metadata = Vec::new();
    for section in file.sections().filter(|s| s.name() == Ok(".modinfo")) {
        for entry in section.data()?.split(|b| *b == 0) {
            let value = std::str::from_utf8(entry)?;
            if value.contains("parmtype=") || value.contains("parm=") {
                let entry = value.strip_prefix(prefix).context("modinfo prefix")?;
                ensure!(
                    entry.starts_with("parm"),
                    "unexpected modinfo prefix: {value}"
                );
                metadata.push(entry.to_string());
            }
        }
    }
    Ok((parameters, metadata))
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(args.len() == 2, "usage: seg1_param_compare NATIVE.o C.o");
    let builtin = args[0].to_string_lossy().ends_with("_builtin.o");
    let native = read(
        Path::new(&args[0]),
        if builtin { "lunar_params." } else { "" },
    )?;
    let legacy = read(
        Path::new(&args[1]),
        if builtin { "lunar_params_old." } else { "" },
    )?;
    ensure!(
        native == legacy,
        "parameter ABI differs:\nnative {native:#?}\nlegacy {legacy:#?}"
    );
    ensure!(
        native.0.len() == 7 && native.1.len() == 7,
        "sample coverage changed"
    );
    for (name, parameter) in native.0 {
        println!("{name}: {parameter:?} PASS");
    }
    println!("7 descriptors: name/module/ops/perm/level/flags/arg/default/const/alignment PASS");
    println!("7 parameter modinfo strings in identical order PASS");
    Ok(())
}
