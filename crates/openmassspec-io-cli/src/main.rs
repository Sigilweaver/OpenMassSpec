//! `vendor2mzml`: convert Thermo / Bruker / Waters / Agilent / SCIEX / Shimadzu acquisitions to mzML,
//! print a one-pass summary of one, or validate a vendor or mzML input
//! against the openmassspec-core conformance harness.

mod mzml_reader;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Args, Parser, Subcommand, ValueEnum};
use flate2::write::GzEncoder;
use flate2::Compression;
use openmassspec_core::conformance::assert_iter_invariants;
use openmassspec_core::{Check, Leniency, RecordErrorPolicy, SpectrumRecord, WriteSummary};
use openmassspec_io::{
    collect, collect_centroided_with, convert_to_mzml_writer, detect_format, ConvertOptions,
    Detected,
};

#[derive(Parser, Debug)]
#[command(
    name = "vendor2mzml",
    version,
    long_version = long_version_str(),
    about = "Convert Thermo / Bruker / Waters / Agilent / SCIEX / Shimadzu raw acquisitions to mzML."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Convert a vendor acquisition to mzML.
    Convert(ConvertArgs),
    /// Print a one-pass summary of a vendor acquisition without writing mzML.
    Info(InfoArgs),
    /// Run the openmassspec-core conformance harness against a vendor
    /// acquisition or an mzML file. Exits 0 on pass, 2 on unsupported
    /// input, 3 on conformance failure.
    Validate(ValidateArgs),
}

#[derive(Args, Debug)]
struct ConvertArgs {
    /// Input path: a `.raw` file (Thermo), a `.wiff` file (SCIEX), a
    /// `.qgd` / `.lcd` file (Shimadzu), or a `.d/` / `.raw/` bundle
    /// directory (Bruker, Agilent, Waters).
    input: PathBuf,
    /// Output mzML path. Use a `.mzML.gz` extension to write gzipped
    /// output (auto-detected from the file name).
    output: PathBuf,
    /// Emit indexed mzML (writes an `<indexList>` and SHA-1 hash).
    #[arg(long)]
    indexed: bool,
    /// Centroid every profile-mode spectrum before writing (local-maxima
    /// peak picking; already-centroid spectra pass through unchanged).
    #[arg(long)]
    centroid: bool,
    /// Discard picked peaks below this intensity when `--centroid` is
    /// set. Ignored otherwise.
    #[arg(long)]
    centroid_min_intensity: Option<f32>,
    /// Fail at the first spectrum or chromatogram that cannot be decoded
    /// (exit 1; the partial output file is kept and reported as
    /// incomplete). By default unreadable records are left out of the
    /// output, their count is printed on stderr as a warning, and the
    /// exit status is 4.
    #[arg(long)]
    strict: bool,
    /// Let a strict check continue with a warning on the affected record
    /// instead of failing. Repeatable. Checks: `unknown_scan_mode` (the
    /// reader did not say whether a spectrum is profile or centroid: it is
    /// written with no such term, and `--centroid` leaves it unchanged) and
    /// `dangling_precursor_ref` (a precursor names a spectrum that is not in
    /// the output: the reference is dropped), `unknown_collision_energy_unit`
    /// (a collision energy with no unit is written as a unit-less userParam)
    /// and `spectrum_count_shortfall` (a reader that announced more spectra
    /// than it yielded ends with a warning and exit 4 instead of an error).
    #[arg(long = "allow", value_name = "CHECK", value_parser = clap::value_parser!(Check))]
    allow: Vec<Check>,
    /// Directory for the writer's spool file (default: the directory of
    /// the output). Once the encoded spectra pass 64 MiB the writer keeps
    /// them in a file about as large as the output, so point this at a
    /// disk with that much space, not at a small or RAM-backed `/tmp`.
    #[arg(long, value_name = "DIR")]
    spool_dir: Option<PathBuf>,
    /// Emit timing and record counts on stderr in the chosen format.
    #[arg(long, value_enum)]
    profile: Option<ProfileFormat>,
}

#[derive(Args, Debug)]
struct ValidateArgs {
    /// Input path: a vendor acquisition (`.raw` / `.d/` / `.raw/`) or
    /// an mzML file (`.mzml` or `.mzml.gz`; gzip is recognised by content).
    input: PathBuf,
    /// Emit the result as a single JSON object on stdout.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
struct InfoArgs {
    /// Input path.
    input: PathBuf,
    /// Centroid every profile-mode spectrum before summarizing.
    #[arg(long)]
    centroid: bool,
    /// Discard picked peaks below this intensity when `--centroid` is
    /// set. Ignored otherwise.
    #[arg(long)]
    centroid_min_intensity: Option<f32>,
    /// With `--centroid`, let a strict check continue with a warning
    /// (see `convert --help`). Repeatable.
    #[arg(long = "allow", value_name = "CHECK", value_parser = clap::value_parser!(Check))]
    allow: Vec<Check>,
    /// Emit the summary as a single JSON object on stdout.
    #[arg(long)]
    json: bool,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum ProfileFormat {
    Json,
    Text,
}

const LONG_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\n  openmassspec-core ",);

fn long_version_str() -> &'static str {
    use std::sync::OnceLock;
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| format!("{LONG_VERSION}{}", openmassspec_core::VERSION))
        .as_str()
}

fn main() -> ExitCode {
    match Cli::parse().cmd {
        Cmd::Convert(args) => run_convert(args),
        Cmd::Info(args) => run_info(args),
        Cmd::Validate(args) => run_validate(args),
    }
}

// ---------------------------------------------------------------------
// convert
// ---------------------------------------------------------------------

/// The message for an input that cannot be stat-ed (missing, permission
/// denied, I/O error), so it is not mistaken for an unsupported format.
fn input_read_error(input: &Path) -> Option<String> {
    match std::fs::metadata(input) {
        Ok(_) => None,
        Err(e) => Some(format!("cannot read {}: {e}", input.display())),
    }
}

/// Print an unreadable input as that error and return the exit code.
fn check_input_readable(input: &Path) -> Result<(), ExitCode> {
    match input_read_error(input) {
        None => Ok(()),
        Some(msg) => {
            eprintln!("error: {msg}");
            Err(ExitCode::from(1))
        }
    }
}

fn run_convert(args: ConvertArgs) -> ExitCode {
    if let Err(code) = check_input_readable(&args.input) {
        return code;
    }
    let Some(detected) = detect_format(&args.input) else {
        eprintln!(
            "error: {} does not look like a supported vendor format",
            args.input.display()
        );
        eprintln!(
            "  (recognized: Thermo .raw, Bruker .d/, Waters .raw/, Agilent .d/, SCIEX .wiff, Shimadzu .qgd/.lcd)"
        );
        return ExitCode::from(1);
    };
    eprintln!(
        "detected: {} <- {}",
        detected.format.name(),
        args.input.display()
    );

    let t_start = Instant::now();

    let mut writer = match open_writer(&args.output) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: open output: {e}");
            return ExitCode::from(1);
        }
    };
    let policy = if args.strict {
        RecordErrorPolicy::Fail
    } else {
        RecordErrorPolicy::Skip
    };
    let opts = ConvertOptions::new()
        .with_indexed(args.indexed)
        .with_centroid(args.centroid)
        .with_centroid_min_intensity(args.centroid_min_intensity)
        .with_record_error_policy(policy)
        .with_leniency(leniency(&args.allow));
    // The writer holds encoded spectra until the run is read to the end
    // (so <spectrumList count> is exact), spilling past 64 MiB to a
    // temporary file. Put that file next to the output, where the space
    // for the result has to exist anyway, not in the system temp dir,
    // unless `--spool-dir` says otherwise.
    let spool_dir = args
        .spool_dir
        .clone()
        .unwrap_or_else(|| spool_dir_for(&args.output));
    let write = opts.write.clone().with_spool_dir(spool_dir);
    let opts = opts.with_write_options(write);
    let summary = match convert_to_mzml_writer(&detected, &mut writer, &opts) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("  {} is incomplete", args.output.display());
            return ExitCode::from(1);
        }
    };
    if let Err(e) = writer.finish() {
        eprintln!("error: finishing {}: {e}", args.output.display());
        eprintln!("  {} is incomplete", args.output.display());
        return ExitCode::from(1);
    }
    let warned = warn_summary(&summary);
    report(
        args.profile,
        &args.output,
        args.indexed,
        &summary,
        t_start.elapsed().as_secs_f64(),
    );
    if warned {
        // The output is written and valid, but records were left out or
        // could not be reconciled: say so in the exit status too.
        ExitCode::from(EXIT_INCOMPLETE)
    } else {
        ExitCode::SUCCESS
    }
}

/// Exit status of `convert` when the output is complete as written but
/// records were left out or the record count could not be reconciled.
const EXIT_INCOMPLETE: u8 = 4;

fn leniency(allow: &[Check]) -> Leniency {
    allow.iter().cloned().collect()
}

/// Directory for the writer's spool file: the directory of `output`, or
/// the current directory when `output` is a bare file name.
fn spool_dir_for(output: &Path) -> PathBuf {
    match output.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Output sink that keeps its concrete type, so the gzip trailer and the
/// final buffer flush can be finished with their errors reported (both are
/// ignored when these types are merely dropped).
enum OutWriter {
    Plain(BufWriter<File>),
    Gz(GzEncoder<BufWriter<File>>),
}

impl Write for OutWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(w) => w.write(buf),
            Self::Gz(w) => w.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(w) => w.flush(),
            Self::Gz(w) => w.flush(),
        }
    }
}

impl OutWriter {
    /// Write the gzip trailer (if any), flush, and sync a regular file to disk.
    fn finish(self) -> std::io::Result<()> {
        let buf = match self {
            Self::Plain(w) => w,
            Self::Gz(w) => w.finish()?,
        };
        let file = buf
            .into_inner()
            .map_err(std::io::IntoInnerError::into_error)?;
        // Pipes and character devices (`/dev/stdout`) cannot be synced;
        // only a regular file is.
        if file.metadata()?.is_file() {
            file.sync_all()?;
        }
        Ok(())
    }
}

fn open_writer(path: &Path) -> std::io::Result<OutWriter> {
    let f = File::create(path)?;
    let buf = BufWriter::with_capacity(2 << 20, f);
    let is_gz = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".gz"));
    if is_gz {
        Ok(OutWriter::Gz(GzEncoder::new(buf, Compression::default())))
    } else {
        Ok(OutWriter::Plain(buf))
    }
}

/// Print every warning the summary carries. Skipping is the default, so
/// the counts and causes must always reach the user. Returns `true` when
/// records were left out or the record count did not reconcile.
fn warn_summary(summary: &WriteSummary) -> bool {
    let mut incomplete = false;
    if summary.skipped() > 0 {
        incomplete = true;
        eprintln!(
            "warning: skipped {} record(s) ({} spectra, {} chromatograms; {} spectra and {} \
             chromatograms were readable but failed the writer's checks)",
            summary.skipped(),
            summary.spectra_skipped,
            summary.chromatograms_skipped,
            summary.spectra_invalid,
            summary.chromatograms_invalid
        );
        for issue in &summary.issues {
            let id = issue.record_id.as_deref().unwrap_or("-");
            eprintln!(
                "  {:?} #{} ({id}): {}",
                issue.kind, issue.position, issue.cause
            );
        }
        if summary.issues_truncated > 0 {
            eprintln!(
                "  ... and {} more; rerun with --strict to stop at the first one",
                summary.issues_truncated
            );
        }
    }
    if let Some(m) = &summary.spectrum_count_mismatch {
        incomplete = true;
        eprintln!(
            "warning: the reader announced {} spectra but {} were written or skipped; \
             spectra may be missing",
            m.announced, m.accounted
        );
    }
    for (code, n) in &summary.warning_counts {
        eprintln!("warning: {n} record(s) written with warning '{code}' (see the userParams)");
    }
    incomplete
}

fn report(
    profile: Option<ProfileFormat>,
    output: &Path,
    indexed: bool,
    summary: &WriteSummary,
    elapsed_sec: f64,
) {
    match profile {
        None => {
            let tag = if indexed { " (indexed)" } else { "" };
            eprintln!(
                "wrote {} ({} spectra, {} chromatograms) in {:.1}s{tag}",
                output.display(),
                summary.spectra_written,
                summary.chromatograms_written,
                elapsed_sec
            );
        }
        Some(ProfileFormat::Text) => {
            eprintln!(
                "output={} indexed={} spectra={} spectra_skipped={} chromatograms={} \
                 chromatograms_skipped={} elapsed_sec={:.3}",
                output.display(),
                indexed,
                summary.spectra_written,
                summary.spectra_skipped,
                summary.chromatograms_written,
                summary.chromatograms_skipped,
                elapsed_sec
            );
        }
        Some(ProfileFormat::Json) => {
            let out_str = output.display().to_string();
            eprintln!(
                "{{\"output\":{:?},\"indexed\":{},\"spectra\":{},\"spectra_skipped\":{},\
                 \"chromatograms\":{},\"chromatograms_skipped\":{},\"elapsed_sec\":{:.3}}}",
                out_str,
                indexed,
                summary.spectra_written,
                summary.spectra_skipped,
                summary.chromatograms_written,
                summary.chromatograms_skipped,
                elapsed_sec
            );
        }
    }
}

// ---------------------------------------------------------------------
// info
// ---------------------------------------------------------------------

fn run_info(args: InfoArgs) -> ExitCode {
    if let Err(code) = check_input_readable(&args.input) {
        return code;
    }
    let Some(detected) = detect_format(&args.input) else {
        eprintln!(
            "error: {} does not look like a supported vendor format",
            args.input.display()
        );
        return ExitCode::from(1);
    };
    let t_start = Instant::now();
    let collect_result = if args.centroid {
        collect_centroided_with(
            &detected,
            args.centroid_min_intensity,
            &leniency(&args.allow),
        )
    } else {
        collect(&detected)
    };
    let (records, metadata) = match collect_result {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: collect: {e}");
            return ExitCode::from(1);
        }
    };
    let summary = summarize(
        &detected,
        &metadata,
        &records,
        t_start.elapsed().as_secs_f64(),
    );

    if args.json {
        println!("{}", summary.to_json());
    } else {
        summary.print_text();
    }
    ExitCode::SUCCESS
}

struct Summary {
    vendor: &'static str,
    path: PathBuf,
    instrument: String,
    instrument_accession: String,
    source_format: String,
    native_id_format: String,
    software: String,
    spectrum_count: usize,
    ms_levels: BTreeMap<u32, usize>,
    polarity_counts: BTreeMap<String, usize>,
    /// `None` when no spectrum has a retention time.
    rt_range_sec: Option<(f64, f64)>,
    spectra_without_rt: usize,
    /// Checks the format declares it never states (`RunMetadata::unstated`).
    unstated: Vec<String>,
    /// Warnings the reader put on the run or on records, by code.
    warning_counts: BTreeMap<String, usize>,
    decode_elapsed_sec: f64,
}

impl Summary {
    fn print_text(&self) {
        println!("vendor:        {}", self.vendor);
        println!("path:          {}", self.path.display());
        println!(
            "instrument:    {} ({})",
            self.instrument, self.instrument_accession
        );
        println!("source format: {}", self.source_format);
        println!("native id:     {}", self.native_id_format);
        println!("software:      {}", self.software);
        println!("spectra:       {}", self.spectrum_count);
        for (lvl, n) in &self.ms_levels {
            println!("  ms{lvl}:         {n}");
        }
        for (pol, n) in &self.polarity_counts {
            println!("  {pol:>3}:         {n}");
        }
        if let Some((lo, hi)) = self.rt_range_sec {
            println!(
                "rt range:      {:.3} - {:.3} s ({:.2} - {:.2} min)",
                lo,
                hi,
                lo / 60.0,
                hi / 60.0
            );
        }
        if self.spectra_without_rt > 0 {
            println!("no rt:         {}", self.spectra_without_rt);
        }
        if !self.unstated.is_empty() {
            println!(
                "never stated:  {} (the format cannot say; records written without it are flagged)",
                self.unstated.join(", ")
            );
        }
        for (code, n) in &self.warning_counts {
            println!("warning:       {code} x{n}");
        }
        println!("decode time:   {:.2} s", self.decode_elapsed_sec);
    }

    fn to_json(&self) -> String {
        let ms = self
            .ms_levels
            .iter()
            .map(|(k, v)| format!("\"{k}\":{v}"))
            .collect::<Vec<_>>()
            .join(",");
        let pol = self
            .polarity_counts
            .iter()
            .map(|(k, v)| format!("\"{k}\":{v}"))
            .collect::<Vec<_>>()
            .join(",");
        let path_str = self.path.display().to_string();
        let rt = |v: Option<f64>| v.map_or_else(|| "null".to_string(), |x| format!("{x:.6}"));
        let unstated = self
            .unstated
            .iter()
            .map(|c| format!("{c:?}"))
            .collect::<Vec<_>>()
            .join(",");
        let warnings = self
            .warning_counts
            .iter()
            .map(|(k, v)| format!("{k:?}:{v}"))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"vendor\":\"{}\",\"path\":{:?},\"instrument\":{:?},\
            \"instrument_accession\":\"{}\",\"source_format\":{:?},\
            \"native_id_format\":{:?},\"software\":{:?},\
            \"spectrum_count\":{},\"ms_levels\":{{{}}},\
            \"polarity_counts\":{{{}}},\"rt_min_sec\":{},\
            \"rt_max_sec\":{},\"spectra_without_rt\":{},\
            \"unstated\":[{}],\"warning_counts\":{{{}}},\
            \"decode_elapsed_sec\":{:.3}}}",
            self.vendor,
            path_str,
            self.instrument,
            self.instrument_accession,
            self.source_format,
            self.native_id_format,
            self.software,
            self.spectrum_count,
            ms,
            pol,
            rt(self.rt_range_sec.map(|r| r.0)),
            rt(self.rt_range_sec.map(|r| r.1)),
            self.spectra_without_rt,
            unstated,
            warnings,
            self.decode_elapsed_sec,
        )
    }
}

fn summarize(
    detected: &Detected,
    meta: &openmassspec_core::RunMetadata,
    records: &[SpectrumRecord],
    decode_elapsed_sec: f64,
) -> Summary {
    let mut ms_levels: BTreeMap<u32, usize> = BTreeMap::new();
    let mut polarity_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut rt_min = f64::INFINITY;
    let mut rt_max = f64::NEG_INFINITY;
    let mut spectra_without_rt = 0usize;
    let mut warning_counts: BTreeMap<String, usize> = BTreeMap::new();
    for w in &meta.warnings {
        *warning_counts.entry(w.kind.code().to_string()).or_insert(0) += 1;
    }
    for r in records {
        for w in &r.warnings {
            *warning_counts.entry(w.kind.code().to_string()).or_insert(0) += 1;
        }
        *ms_levels.entry(r.ms_level).or_insert(0) += 1;
        let key = match r.polarity {
            Some(openmassspec_core::Polarity::Positive) => "pos",
            Some(openmassspec_core::Polarity::Negative) => "neg",
            Some(other) => other.as_str(),
            None => "unk",
        };
        *polarity_counts.entry(key.to_string()).or_insert(0) += 1;
        if let Some(rt) = r.retention_time_sec {
            rt_min = rt_min.min(rt);
            rt_max = rt_max.max(rt);
        } else {
            spectra_without_rt += 1;
        }
    }
    let rt_range_sec = rt_min.is_finite().then_some((rt_min, rt_max));
    Summary {
        vendor: detected.format.name(),
        path: detected.path.clone(),
        instrument: meta.instrument.name.to_string(),
        instrument_accession: meta.instrument.accession.to_string(),
        source_format: format!(
            "{} ({})",
            meta.source_file_format.name, meta.source_file_format.accession
        ),
        native_id_format: format!(
            "{} ({})",
            meta.native_id_format.name, meta.native_id_format.accession
        ),
        software: format!("{} {}", meta.software_name, meta.software_version),
        spectrum_count: records.len(),
        ms_levels,
        polarity_counts,
        rt_range_sec,
        spectra_without_rt,
        unstated: meta
            .unstated
            .iter()
            .map(|c| c.as_str().to_string())
            .collect(),
        warning_counts,
        decode_elapsed_sec,
    }
}

// ---------------------------------------------------------------------
// validate
// ---------------------------------------------------------------------

fn run_validate(args: ValidateArgs) -> ExitCode {
    let t_start = Instant::now();

    if let Some(msg) = input_read_error(&args.input) {
        emit_validate_result(args.json, &args.input, "error", 0, Err(&msg), 0.0);
        return ExitCode::from(1);
    }

    // 1) Vendor input wins if detect_format recognizes it.
    let records_res: Result<(Vec<SpectrumRecord>, &'static str), String> =
        if let Some(detected) = detect_format(&args.input) {
            let vendor = detected.format.name();
            match collect(&detected) {
                Ok((records, _meta)) => Ok((records, vendor)),
                Err(e) => Err(format!("collect: {e}")),
            }
        } else if mzml_reader::looks_like_mzml(&args.input) {
            match mzml_reader::read_mzml_records(&args.input) {
                Ok(records) => Ok((records, "mzML")),
                Err(e) => Err(format!("read mzML: {e}")),
            }
        } else {
            emit_validate_result(
                args.json,
                &args.input,
                "unknown",
                0,
                Err("input is not a recognized vendor format or mzML file"),
                0.0,
            );
            return ExitCode::from(2);
        };
    let (records, kind) = match records_res {
        Ok(p) => p,
        Err(e) => {
            emit_validate_result(
                args.json,
                &args.input,
                "error",
                0,
                Err(&e),
                t_start.elapsed().as_secs_f64(),
            );
            return ExitCode::from(1);
        }
    };

    let count = records.len();
    let not_compared = instrument_summary_count(&records);
    let result = assert_iter_invariants(records);
    let elapsed = t_start.elapsed().as_secs_f64();
    match result {
        Ok(n) => {
            emit_validate_result_full(
                args.json,
                &args.input,
                kind,
                n,
                Ok(()),
                None,
                not_compared,
                elapsed,
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            let msg = format!("{}", e);
            let variant = conformance_variant(&e);
            emit_validate_result_full(
                args.json,
                &args.input,
                kind,
                count,
                Err(&msg),
                Some(variant),
                not_compared,
                elapsed,
            );
            ExitCode::from(3)
        }
    }
}

fn conformance_variant(e: &openmassspec_core::conformance::ConformanceError) -> &'static str {
    use openmassspec_core::conformance::ConformanceError as C;
    match e {
        C::PeakArrayLengthMismatch { .. } => "PeakArrayLengthMismatch",
        C::MobilityArrayLengthMismatch { .. } => "MobilityArrayLengthMismatch",
        C::TicMismatch { .. } => "TicMismatch",
        C::BasePeakIntensityMismatch { .. } => "BasePeakIntensityMismatch",
        C::MissingPrecursor { .. } => "MissingPrecursor",
        C::RetentionTimeNonMonotonic { .. } => "RetentionTimeNonMonotonic",
        C::IndexSequence { .. } => "IndexSequence",
        C::EmptySpectrum { .. } => "EmptySpectrum",
        C::Source { .. } => "Source",
        _ => "Other",
    }
}

fn emit_validate_result(
    json: bool,
    input: &Path,
    kind: &str,
    spectrum_count: usize,
    result: Result<(), &str>,
    elapsed_sec: f64,
) {
    emit_validate_result_full(
        json,
        input,
        kind,
        spectrum_count,
        result,
        None,
        0,
        elapsed_sec,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_validate_result_full(
    json: bool,
    input: &Path,
    kind: &str,
    spectrum_count: usize,
    result: Result<(), &str>,
    variant: Option<&'static str>,
    not_compared: usize,
    elapsed_sec: f64,
) {
    let ok = result.is_ok();
    let err = result.err().unwrap_or("");
    if json {
        let path_str = input.display().to_string();
        let variant_field = match variant {
            Some(v) => format!(",\"error_kind\":\"{v}\""),
            None => String::new(),
        };
        let err_field = if ok {
            String::new()
        } else {
            format!(",\"error\":{:?}{}", err, variant_field)
        };
        println!(
            "{{\"ok\":{},\"input\":{:?},\"kind\":\"{}\",\"spectrum_count\":{},\"summaries_not_compared\":{},\"elapsed_sec\":{:.3}{}}}",
            ok, path_str, kind, spectrum_count, not_compared, elapsed_sec, err_field
        );
    } else if ok {
        eprintln!(
            "ok: {} ({} spectra, {:.2}s, {})",
            input.display(),
            spectrum_count,
            elapsed_sec,
            kind
        );
    } else {
        eprintln!("FAIL: {} ({}): {}", input.display(), kind, err);
    }
    if !json && not_compared > 0 {
        eprintln!(
            "note: on {not_compared} spectra the reported total and base peak are the \
             instrument's own measurement and were not compared with the peaks"
        );
    }
}

/// Spectra whose declared total or base peak the conformance harness does not
/// compare with the arrays, because the reader marks them as a separate
/// instrument measurement.
fn instrument_summary_count(records: &[SpectrumRecord]) -> usize {
    records
        .iter()
        .filter(|r| {
            r.summary_basis == Some(openmassspec_core::SummaryBasis::Instrument)
                && (r.total_ion_current.is_some() || r.base_peak_intensity.is_some())
        })
        .count()
}
