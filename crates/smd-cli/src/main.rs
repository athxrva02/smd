//! First-increment CLI. File commands inspect source; the demo uses only the
//! in-memory reference profile. No command claims a durable document authority.

use serde_json::json;
use smd_core::{Operation, ProposalRequest, ReferenceEngine};
use smd_markdown::{BlockKind, ParsedDocument};
use std::{
    error::Error,
    ffi::OsString,
    fs::File,
    io::{Read, Write},
    path::Path,
};

fn main() {
    if let Err(error) = run(std::env::args_os().skip(1).collect()) {
        eprintln!("smd: {error}");
        std::process::exit(3);
    }
}

fn emit(value: serde_json::Value) -> Result<(), Box<dyn Error>> {
    let bytes = serde_json::to_vec_pretty(&value)?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("metadata response exceeds 2 MiB; use a smaller input document".into());
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&bytes)?;
    out.write_all(b"\n")?;
    Ok(())
}

fn preview(text: &str, budget: usize) -> &str {
    let mut end = text.len().min(budget);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn load(path: &Path) -> Result<ParsedDocument, Box<dyn Error>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(smd_markdown::MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > smd_markdown::MAX_SOURCE_BYTES {
        return Err("document exceeds the 100 MiB inspection limit".into());
    }
    Ok(ParsedDocument::parse(String::from_utf8(bytes)?)?)
}

fn run(args: Vec<OsString>) -> Result<(), Box<dyn Error>> {
    let command = match args.first() {
        None => "help",
        Some(value) => value.to_str().ok_or("command must be valid UTF-8")?,
    };
    match command {
        "help" | "--help" | "-h" if args.len() <= 1 => {
            println!(
                "SMD 0.1 reference tools\n\n  smd inspect FILE\n  smd outline FILE\n  smd read FILE --start BYTE --end BYTE\n  smd demo\n  smd doctor\n\nFile commands are read-only. The transaction demo is in-memory and non-durable."
            );
            Ok(())
        }
        "inspect" | "outline" if args.len() == 2 => {
            let doc = load(Path::new(&args[1]))?;
            let sections: Vec<_> = doc.sections().iter().take(1000).map(|s| json!({"local_heading":s.heading,"local_parent_heading":s.parent,"level":s.level,"title":preview(&s.title,256),"title_truncated":s.title.len()>256,"range":s.range})).collect();
            let mut value = json!({"profile":"smd-inspect/0.1","persistent":false,"dialect":smd_markdown::DIALECT,"source_bytes":doc.source().len(),"sections":sections,"omitted_sections":doc.sections().len().saturating_sub(1000)});
            if command == "inspect" {
                value["blocks"] =
                    serde_json::to_value(doc.blocks().iter().take(1000).collect::<Vec<_>>())?;
                value["omitted_blocks"] = json!(doc.blocks().len().saturating_sub(1000));
                value["references"] = json!(doc.references().iter().take(1000).map(|r|json!({"label":preview(&r.label,256),"destination":preview(&r.destination,512),"title":r.title.as_deref().map(|t|preview(t,256)),"range":r.range,"preview_truncated":r.label.len()>256 || r.destination.len()>512 || r.title.as_ref().is_some_and(|t|t.len()>256)})).collect::<Vec<_>>());
                value["omitted_references"] = json!(doc.references().len().saturating_sub(1000));
                value["preamble"] = json!(doc.preamble());
                value["identity_note"] =
                    json!("Parser-local node numbers are not stable SMD block IDs.");
            }
            emit(value)
        }
        "read" if args.len() == 6 && args[2] == "--start" && args[4] == "--end" => {
            let start: usize = args[3]
                .to_str()
                .ok_or("start must be UTF-8 digits")?
                .parse()?;
            let end: usize = args[5]
                .to_str()
                .ok_or("end must be UTF-8 digits")?
                .parse()?;
            if end.saturating_sub(start) > 1024 * 1024 {
                return Err("read output exceeds 1 MiB; request a smaller range".into());
            }
            let doc = load(Path::new(&args[1]))?;
            std::io::stdout()
                .lock()
                .write_all(doc.read(start..end)?.as_bytes())?;
            Ok(())
        }
        "doctor" if args.len() == 1 => {
            let dir = tempfile::tempdir()?;
            let probe = smd_store::SqliteProbe::create(dir.path().join("probe.sqlite"))?;
            probe.integrity_check()?;
            emit(
                json!({"profile":"sqlite-configuration-probe","document_store_implemented":false,"integrity_check":"ok","settings":probe.settings()}),
            )
        }
        "demo" if args.len() == 1 => demo(),
        _ => Err("invalid command or arguments; run smd --help".into()),
    }
}

fn demo() -> Result<(), Box<dyn Error>> {
    let mut engine = ReferenceEngine::new()?;
    let requirement = engine.import(
        "requirements.md",
        "# Requirements\n\nTimeout is 30 seconds.\n",
    )?;
    let runbook = engine.import("runbook.md", "# Runbook\n\nWait up to 30 seconds.\n")?;
    let requirement_block = engine
        .document(requirement)?
        .blocks
        .into_iter()
        .find(|b| b.kind == BlockKind::Paragraph)
        .ok_or("requirement paragraph missing")?;
    let runbook_block = engine
        .document(runbook)?
        .blocks
        .into_iter()
        .find(|b| b.kind == BlockKind::Paragraph)
        .ok_or("runbook paragraph missing")?;
    let first = engine.open_context()?;
    engine.read_block(first, requirement, requirement_block.id, false)?;
    engine.read_block(first, runbook, runbook_block.id, false)?;
    let stale = engine.propose(ProposalRequest {
        context_id: first,
        operations: vec![Operation::ReplaceBlock {
            document_id: runbook,
            block_id: runbook_block.id,
            expected_source: runbook_block.source_revision,
            expected_kind: "paragraph".into(),
            markdown: "Allow up to 30 seconds for completion.".into(),
        }],
        additional_preconditions: vec![],
        parent_proposal_id: None,
        proposal_ticket: None,
    })?;
    let second = engine.open_context()?;
    let change = engine.propose(ProposalRequest {
        context_id: second,
        operations: vec![Operation::ReplaceBlock {
            document_id: requirement,
            block_id: requirement_block.id,
            expected_source: requirement_block.source_revision,
            expected_kind: "paragraph".into(),
            markdown: "Timeout is 5 seconds.".into(),
        }],
        additional_preconditions: vec![],
        parent_proposal_id: None,
        proposal_ticket: None,
    })?;
    engine.commit(change.id, &change.commit_ticket)?;
    let conflict = match engine.commit(stale.id, &stale.commit_ticket) {
        Err(error) => error,
        Ok(_) => return Err("reference engine accepted an obsolete premise".into()),
    };
    if conflict.kind != smd_types::ErrorKind::StaleRead {
        return Err(format!("expected STALE_READ, received {conflict}").into());
    }
    let fresh = engine.open_context()?;
    let current = engine.read_block(fresh, runbook, runbook_block.id, false)?;
    engine.read_document(fresh, requirement)?;
    let corrected = engine.propose(ProposalRequest {
        context_id: fresh,
        operations: vec![Operation::ReplaceBlock {
            document_id: runbook,
            block_id: current.id,
            expected_source: current.source_revision,
            expected_kind: "paragraph".into(),
            markdown: "Allow up to 5 seconds for completion.".into(),
        }],
        additional_preconditions: vec![],
        parent_proposal_id: Some(stale.id),
        proposal_ticket: None,
    })?;
    let accepted = engine.commit(corrected.id, &corrected.commit_ticket)?;
    let retry = engine.commit(corrected.id, &corrected.commit_ticket)?;
    emit(
        json!({"profile":"smd-reference/0.1","durable":false,"stale_proposal_error":conflict.kind,"accepted_sequence":accepted.sequence.to_string(),"retry_replayed":retry.replayed,"runbook":engine.document(runbook)?.markdown}),
    )
}
