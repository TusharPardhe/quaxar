//! Ledger object format registry ported from `LedgerFormats.*`.

use std::sync::OnceLock;

use crate::keylet::{LedgerEntryType, ledger_entry_type_from_code};
use crate::known_formats::{KnownFormatItem, KnownFormats, KnownFormatsError};
use crate::sfield::get_field_by_symbol;
use crate::so_template::{SOEStyle, SOElement, SOTemplate};

/// rippled `DeletionBlocker` (#8869): whether a ledger entry blocks deletion
/// of the account that owns it. `No` means the entry is owned but does not
/// block, either because AccountDelete removes it or because it is not an
/// obligation. `Unowned` means no account owns the entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeletionBlocker {
    Yes,
    No,
    Unowned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerFormatMetadata {
    pub tag_name: &'static str,
    pub rpc_name: &'static str,
    pub deletion_blocker: DeletionBlocker,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerFormats {
    formats: KnownFormats<LedgerEntryType, LedgerFormatMetadata>,
    common_fields: Vec<SOElement>,
}

#[derive(Debug)]
pub(crate) struct LedgerFormatFieldSpec {
    field_symbol: &'static str,
    style: SOEStyle,
}

#[derive(Debug)]
pub(crate) struct LedgerFormatSpecInit {
    tag_name: &'static str,
    value: u16,
    name: &'static str,
    rpc_name: &'static str,
    deletion_blocker: DeletionBlocker,
    field_specs: &'static [LedgerFormatFieldSpec],
}

impl LedgerFormats {
    fn build() -> Result<Self, KnownFormatsError> {
        let common_fields = build_elements(LEDGER_COMMON_FIELD_SPECS)?;
        let mut formats = KnownFormats::new("LedgerFormats");

        for spec in LEDGER_FORMAT_SPECS {
            let unique_fields = build_elements(spec.field_specs)?;
            let so_template = SOTemplate::new(unique_fields, common_fields.clone())?;
            formats.add(
                spec.name,
                ledger_entry_type_from_code(spec.value)
                    .expect("generated ledger format must map to LedgerEntryType"),
                so_template,
                LedgerFormatMetadata {
                    tag_name: spec.tag_name,
                    rpc_name: spec.rpc_name,
                    deletion_blocker: spec.deletion_blocker,
                },
            )?;
        }

        Ok(Self {
            formats,
            common_fields,
        })
    }

    pub fn get_instance() -> &'static Self {
        static INSTANCE: OnceLock<LedgerFormats> = OnceLock::new();
        INSTANCE.get_or_init(|| Self::build().expect("LedgerFormats registry should build"))
    }

    pub fn get_common_fields(&self) -> &[SOElement] {
        &self.common_fields
    }

    pub fn find_type_by_name(&self, name: &str) -> Result<LedgerEntryType, KnownFormatsError> {
        self.formats.find_type_by_name(name)
    }

    pub fn find_by_type(
        &self,
        type_: LedgerEntryType,
    ) -> Option<&KnownFormatItem<LedgerEntryType, LedgerFormatMetadata>> {
        self.formats.find_by_type(type_)
    }

    pub fn find_by_name(
        &self,
        name: &str,
    ) -> Option<&KnownFormatItem<LedgerEntryType, LedgerFormatMetadata>> {
        self.formats.find_by_name(name)
    }

    /// The `DeletionBlocker` of a ledger entry type from rippled's
    /// `ledger_entries.macro`, or `None` for a type rippled does not define.
    pub fn deletion_blocker(&self, type_: LedgerEntryType) -> Option<DeletionBlocker> {
        self.find_by_type(type_)
            .map(|item| item.metadata().deletion_blocker)
    }

    pub fn iter(
        &self,
    ) -> impl Iterator<Item = &KnownFormatItem<LedgerEntryType, LedgerFormatMetadata>> {
        self.formats.iter()
    }
}

fn build_elements(specs: &[LedgerFormatFieldSpec]) -> Result<Vec<SOElement>, KnownFormatsError> {
    specs
        .iter()
        .map(|spec| {
            SOElement::new(get_field_by_symbol(spec.field_symbol), spec.style).map_err(Into::into)
        })
        .collect()
}

include!("generated_ledger_format_specs.rs");
