use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct ProbeDiagnostic {
    pub(crate) rule: String,
    pub(crate) message: String,
    pub(crate) file: String,
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) byte_start: usize,
    pub(crate) byte_end: usize,
    pub(crate) fixable: bool,
    pub(crate) replacement: Option<String>,
}

pub(crate) struct Unit<'a> {
    pub(crate) id: &'a str,
    pub(crate) pkg_name: Option<&'a str>,
    pub(crate) crate_name: &'a str,
    pub(crate) is_test: bool,
    /// Sorted classes `bin`, `lib`, and `proc-macro`, matching Cargo target kinds.
    pub(crate) crate_types: &'a [&'static str],
}

pub(crate) struct Results<'a> {
    pub(crate) files: &'a [String],
    pub(crate) skipped_boundaries: usize,
    pub(crate) token_hashes: &'a BTreeMap<String, String>,
    pub(crate) file_digests: &'a BTreeMap<String, String>,
    pub(crate) diagnostics: &'a [ProbeDiagnostic],
}

#[derive(Serialize)]
struct Probe<'a> {
    schema: u32,
    library: &'static str,
    version: &'static str,
    compiler: &'static str,
    run_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    invocation_id: Option<&'a str>,
    unit_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pkg_name: Option<&'a str>,
    crate_name: &'a str,
    is_test: bool,
    crate_types: &'a [&'static str],
    files: &'a [String],
    skipped_boundaries: usize,
    token_hashes: &'a BTreeMap<String, String>,
    file_digests: &'a BTreeMap<String, String>,
    diagnostics: &'a [ProbeDiagnostic],
}

pub(crate) const RUN_ID: &str = "STATEMENT_SPACING_RUN_ID";
// Deliberately absent from env-depinfo: a per-invocation nonce there would
// make Cargo rerun every unit and defeat per-unit probe reuse.
const INVOCATION_ID: &str = "STATEMENT_SPACING_INVOCATION_ID";

pub(crate) fn emit(unit: &Unit<'_>, results: &Results<'_>) -> std::io::Result<()> {
    let Some(directory) = std::env::var_os("STATEMENT_SPACING_PROBE_DIR") else {
        return Ok(());
    };
    let Some(run_id) = std::env::var_os(RUN_ID) else {
        return Ok(());
    };
    let directory = PathBuf::from(directory);
    let run_id = run_id.to_string_lossy();
    let invocation_id = std::env::var(INVOCATION_ID).ok();
    let data = Probe {
        schema: 1,
        library: "statement_spacing",
        version: env!("CARGO_PKG_VERSION"),
        compiler: include_str!(concat!(env!("OUT_DIR"), "/compiler.txt")),
        run_id: &run_id,
        invocation_id: invocation_id.as_deref(),
        unit_id: unit.id,
        pkg_name: unit.pkg_name,
        crate_name: unit.crate_name,
        is_test: unit.is_test,
        crate_types: unit.crate_types,
        files: results.files,
        skipped_boundaries: results.skipped_boundaries,
        token_hashes: results.token_hashes,
        file_digests: results.file_digests,
        diagnostics: results.diagnostics,
    };
    let temporary = directory.join(format!("{}.{}.tmp", unit.id, std::process::id()));
    std::fs::write(
        &temporary,
        serde_json::to_vec(&data).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(temporary, directory.join(format!("{}.json", unit.id)))
}
