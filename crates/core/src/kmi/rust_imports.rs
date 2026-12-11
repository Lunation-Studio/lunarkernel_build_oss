//! Feature imports and the Rust definitions they can name.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail, ensure};

use crate::build::manifest::deps::is_import_source;
use lunar_plugin_api::scan::{DefinedKind, Parsed, ProviderFile, ProviderIndex};

pub(crate) use lunar_plugin_api::scan::ImportSignature as Signature;

/// How lunar prints a [`Signature`].
pub(crate) trait SignatureExt {
    fn display(&self) -> String;
}

impl SignatureExt for Signature {
    fn display(&self) -> String {
        format!("fn({}) -> {}", self.params.join(", "), self.ret)
    }
}

#[derive(Debug)]
pub(crate) enum Symbol {
    Data,
    Function,
    Export(Result<Signature, String>),
}

impl Symbol {
    pub(crate) fn check(&self, imported: Option<&Signature>) -> Result<()> {
        match (self, imported) {
            (Self::Data, None) | (Self::Function, Some(_)) => Ok(()),
            (Self::Data, Some(_)) => bail!("imports a function, but the provider defines data"),
            (_, None) => bail!("imports data, but the provider defines a function"),
            (Self::Export(Err(err)), Some(_)) => {
                bail!("cannot derive the provider's signature: {err}")
            }
            (Self::Export(Ok(expected)), Some(actual)) => {
                ensure!(
                    actual == expected,
                    "signature mismatch: expected {}, found {}",
                    expected.display(),
                    actual.display()
                );
                Ok(())
            }
        }
    }
}

pub(crate) use lunar_plugin_api::scan::Import;

/// What the provider whose provider facts are `provided` defines for its importers: the
/// data and functions of its import sources, a later file of a name in path order replacing
/// an earlier one, then its exports with the signatures they derive. The C name of a
/// `#[c_header]` bridge counts too when the provider's export golden `goldens` lists it.
pub(crate) fn symbols(
    provided: &ProviderIndex,
    goldens: Option<&BTreeSet<String>>,
) -> BTreeMap<String, Symbol> {
    let mut files: Vec<&ProviderFile> = provided
        .files
        .iter()
        .filter(|file| is_import_source(&file.path))
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut symbols = BTreeMap::new();
    for file in &files {
        for defined in &file.defined {
            let symbol = match defined.kind {
                DefinedKind::Data => Symbol::Data,
                DefinedKind::Function => Symbol::Function,
            };
            symbols.insert(defined.name.clone(), symbol);
        }
    }
    let mut signatures = BTreeMap::new();
    for export in files.iter().flat_map(|file| &file.exports) {
        let signature = match &export.signature {
            Parsed::Ok { value } => Ok(value.clone()),
            Parsed::Error { message } => Err(message.clone()),
        };
        if let Some(alias) = &export.alias
            && goldens.is_some_and(|names| names.contains(alias))
        {
            signatures
                .entry(alias.clone())
                .or_insert_with(|| signature.clone());
        }
        signatures.insert(export.name.clone(), signature);
    }
    symbols.extend(
        signatures
            .into_iter()
            .map(|(name, signature)| (name, Symbol::Export(signature))),
    );
    symbols
}
