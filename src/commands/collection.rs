//! Collection commands: the shared holdings engine plus the collection-only
//! import/export, value history, value change, movers, and visibility.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::{Args, Subcommand, ValueEnum};

use super::holdings::{self, CopyFilter, ListFilter, ProductHoldingCommand, Surface};
use super::push_opt;
use super::{CardExportFormat, Ctx};
use crate::models::*;
use crate::output::table;

#[derive(Debug, Args)]
pub struct CollectionArgs {
    pub game: String,
    #[command(subcommand)]
    pub command: CollectionCommand,
}

#[derive(Debug, Subcommand)]
pub enum CollectionCommand {
    /// List owned cards.
    List {
        #[command(flatten)]
        filter: ListFilter,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long)]
        page_size: Option<u32>,
    },
    /// Show owned counts for one card.
    Get { card_id: String },
    /// Set the absolute owned counts for a card (both zero removes it).
    Set {
        card_id: String,
        #[arg(long, default_value_t = 0)]
        qty: i64,
        #[arg(long, default_value_t = 0)]
        foil: i64,
    },
    /// Increment the owned counts for a card.
    Add {
        card_id: String,
        #[arg(long, default_value_t = 1)]
        qty: i64,
        #[arg(long, default_value_t = 0)]
        foil: i64,
    },
    /// Change the owned counts for a card by signed deltas, atomically.
    ///
    /// The server applies the change in one step (`--qty -1` takes one copy off),
    /// so it never races another edit the way `add` can. Removals stop at zero, and
    /// both counts reaching zero removes the card. Needs a server with the adjust
    /// route; `add` / `set` work against older ones.
    Adjust {
        card_id: String,
        /// Change to the regular count, e.g. `2` or `-1`.
        #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
        qty: i32,
        /// Change to the foil count, e.g. `1` or `-1`.
        #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
        foil: i32,
    },
    /// Remove a card from the collection.
    Remove { card_id: String },
    /// Collection value / copy summary.
    Summary {
        #[arg(long)]
        set: Option<String>,
        #[arg(long)]
        related: bool,
    },
    /// Per-set owned aggregates.
    Sets {
        /// Per-unit bulk price cutoff in USD cents (default $1) — splits each set
        /// tile's bulk subtotal out of its value.
        #[arg(long, value_name = "CENTS")]
        bulk_max: Option<i64>,
    },
    /// Where the collection's value sits: copies + value by rarity, colour, card
    /// type and finish, plus the most valuable holdings.
    Breakdown {
        /// Per-unit bulk price cutoff in USD cents (default $1) — splits the bulk
        /// subtotal out of the embedded summary's total.
        #[arg(long, value_name = "CENTS")]
        bulk_max: Option<i64>,
    },
    /// Owned cards in a drop-grouped set, grouped by drop.
    Drops {
        code: String,
        /// Scryfall-style search filter within the set.
        #[arg(short = 'q', long)]
        query: Option<String>,
        #[command(flatten)]
        copies: CopyFilter,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long)]
        page_size: Option<u32>,
    },
    /// Owned cards in a set, grouped by sub-type.
    Subtypes {
        code: String,
        /// Scryfall-style search filter within the set.
        #[arg(short = 'q', long)]
        query: Option<String>,
        #[command(flatten)]
        copies: CopyFilter,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long)]
        page_size: Option<u32>,
    },
    /// Batch owned counts for the given card ids.
    Owned { ids: Vec<String> },
    /// Biggest holding-value gainers/losers.
    Movers {
        /// day | week | month | year | two_year | three_year | all_time.
        #[arg(long)]
        window: Option<String>,
    },
    /// How much the collection's value moved over a window.
    ///
    /// Cards, sealed products and the total, each as its value now, its value at the
    /// window's baseline and the signed change — today's holdings re-priced at both
    /// ends.
    ValueChange {
        /// day | week | month | year | two_year | three_year | all_time (default week).
        #[arg(long)]
        window: Option<String>,
    },
    /// Collection value over time.
    ValueHistory {
        #[arg(long)]
        range: Option<String>,
    },
    /// Import a collection from a provider (async; polls to completion).
    Import {
        #[arg(long, value_enum)]
        provider: Provider,
        /// Collection URL or bare id.
        #[arg(long)]
        source: String,
        #[arg(long, value_enum, default_value_t = Mode::Merge)]
        mode: Mode,
        /// Enqueue only; don't poll for completion.
        #[arg(long)]
        no_wait: bool,
    },
    /// Import from a CSV export file (synchronous).
    ImportCsv {
        file: PathBuf,
        #[arg(long, value_enum, default_value_t = Mode::Merge)]
        mode: Mode,
    },
    /// Import from pasted text — a CSV or a card list, sniffed either way
    /// (synchronous). Reads stdin when no file is given (or `-`).
    ImportText {
        file: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = Mode::Merge)]
        mode: Mode,
    },
    /// Poll an import job by id.
    Job {
        job_id: i64,
        /// Poll until the job finishes.
        #[arg(long)]
        wait: bool,
    },
    /// Export the whole collection as a provider-shaped CSV.
    Export {
        #[arg(long, value_enum, default_value_t = ExportFormat::Archidekt)]
        format: ExportFormat,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Export an owned-card search as a `.txt` deck-list (the same filters as
    /// `list`), carrying the real owned counts.
    ExportCards {
        #[command(flatten)]
        filter: ListFilter,
        #[arg(long, value_enum, default_value_t = CardExportFormat::Text)]
        format: CardExportFormat,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Manage public sharing / display prefs for this collection.
    Visibility {
        #[command(subcommand)]
        command: VisibilityCommand,
    },
    /// Manage held sealed products.
    Products {
        #[command(subcommand)]
        command: ProductHoldingCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum VisibilityCommand {
    /// Show the current visibility + display prefs.
    Show,
    /// Update sharing / display prefs.
    Set {
        #[arg(long)]
        public: Option<bool>,
        #[arg(long)]
        value_chart: Option<bool>,
        #[arg(long)]
        movers: Option<bool>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Provider {
    Archidekt,
    Moxfield,
}

impl Provider {
    fn as_str(self) -> &'static str {
        match self {
            Provider::Archidekt => "archidekt",
            Provider::Moxfield => "moxfield",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Mode {
    Overwrite,
    Replace,
    Merge,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Overwrite => "overwrite",
            Mode::Replace => "replace",
            Mode::Merge => "merge",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ExportFormat {
    Archidekt,
    Moxfield,
}

impl ExportFormat {
    fn as_str(self) -> &'static str {
        match self {
            ExportFormat::Archidekt => "archidekt",
            ExportFormat::Moxfield => "moxfield",
        }
    }
}

pub async fn run(ctx: &Ctx, args: CollectionArgs) -> Result<()> {
    let s = Surface {
        base: format!("/api/collection/{}", args.game),
        batch_route: "owned",
        product_batch_route: "owned",
        noun: "Owned",
    };
    match args.command {
        CollectionCommand::List {
            filter,
            page,
            page_size,
        } => holdings::list(ctx, &s, filter, page, page_size).await,
        CollectionCommand::Get { card_id } => holdings::get(ctx, &s, &card_id).await,
        CollectionCommand::Set { card_id, qty, foil } => {
            holdings::set(ctx, &s, &card_id, qty, foil).await
        }
        CollectionCommand::Add { card_id, qty, foil } => {
            holdings::add(ctx, &s, &card_id, qty, foil).await
        }
        CollectionCommand::Adjust { card_id, qty, foil } => {
            holdings::adjust(ctx, &s, &card_id, qty, foil).await
        }
        CollectionCommand::Remove { card_id } => holdings::set(ctx, &s, &card_id, 0, 0).await,
        CollectionCommand::Summary { set, related } => {
            holdings::summary(ctx, &s, set, related, None).await
        }
        CollectionCommand::Sets { bulk_max } => holdings::sets(ctx, &s, bulk_max).await,
        CollectionCommand::Breakdown { bulk_max } => holdings::breakdown(ctx, &s, bulk_max).await,
        CollectionCommand::Drops {
            code,
            query,
            copies,
            page,
            page_size,
        } => holdings::set_drops(ctx, &s, &code, query, copies, page, page_size).await,
        CollectionCommand::Subtypes {
            code,
            query,
            copies,
            page,
            page_size,
        } => holdings::set_subtypes(ctx, &s, &code, query, copies, page, page_size).await,
        CollectionCommand::Owned { ids } => holdings::batch_counts(ctx, &s, ids).await,
        CollectionCommand::Movers { window } => movers(ctx, &s, window).await,
        CollectionCommand::ValueChange { window } => value_change(ctx, &s, window).await,
        CollectionCommand::ValueHistory { range } => value_history(ctx, &s, range).await,
        CollectionCommand::Import {
            provider,
            source,
            mode,
            no_wait,
        } => import(ctx, &s, provider, source, mode, no_wait).await,
        CollectionCommand::ImportCsv { file, mode } => import_csv(ctx, &s, file, mode).await,
        CollectionCommand::ImportText { file, mode } => import_text(ctx, &s, file, mode).await,
        CollectionCommand::Job { job_id, wait } => {
            if wait {
                let job = wait_for_job(ctx, &s, job_id).await?;
                report_job(ctx, &job);
            } else {
                let job = fetch_job(ctx, &s, job_id).await?;
                report_job(ctx, &job);
            }
            Ok(())
        }
        CollectionCommand::Export { format, output } => export(ctx, &s, format, output).await,
        CollectionCommand::ExportCards {
            filter,
            format,
            output,
        } => holdings::export_cards(ctx, &s, filter, format, output).await,
        CollectionCommand::Visibility { command } => visibility(ctx, &s, command).await,
        CollectionCommand::Products { command } => holdings::products(ctx, &s, command).await,
    }
}

async fn value_history(ctx: &Ctx, s: &Surface, range: Option<String>) -> Result<()> {
    let mut q: Vec<(&str, String)> = Vec::new();
    push_opt(&mut q, "range", &range);
    let path = format!("{}/value-history", s.base);
    let body: DataBody<Vec<CollectionValuePoint>> = ctx.client.get_json(&path, &q).await?;
    if ctx.printer.json {
        ctx.printer.json(&body.data)?;
    } else {
        let mut t = table(&["Date", "Cards USD", "Sealed USD"]);
        for p in &body.data {
            t.add_row(vec![
                p.date.clone(),
                crate::output::price(&p.value_usd),
                crate::output::price(&p.sealed_value_usd),
            ]);
        }
        println!("{t}");
    }
    Ok(())
}

async fn value_change(ctx: &Ctx, s: &Surface, window: Option<String>) -> Result<()> {
    let mut q: Vec<(&str, String)> = Vec::new();
    push_opt(&mut q, "window", &window);
    let path = format!("{}/value-change", s.base);
    let vc: CollectionValueChange = ctx.client.get_json(&path, &q).await?;
    if ctx.printer.json {
        ctx.printer.json(&vc)?;
        return Ok(());
    }
    println!("Value change ({})", vc.window);
    if vc.cards.is_empty() && vc.sealed.is_empty() && vc.total.is_empty() {
        println!("No figures yet — nothing owned has captured price history.");
        return Ok(());
    }
    let mut t = table(&["Kind", "As of", "Value", "Previous", "Change", "Change %"]);
    for (kind, v) in [
        ("Cards", &vc.cards),
        ("Sealed", &vc.sealed),
        ("Total", &vc.total),
    ] {
        t.add_row(vec![
            kind.to_string(),
            crate::output::dash(&v.as_of),
            crate::output::price(&v.value_usd),
            crate::output::price(&v.previous_usd),
            signed_usd(&v.change_usd),
            signed_pct(v.change_pct),
        ]);
    }
    println!("{t}");
    ctx.printer
        .note("Today's holdings re-priced at both ends; a finish counts only when priced at both.");
    Ok(())
}

/// A signed 2-dp USD string as `+$3.50` / `-$3.50` / `$0.00`; `—` when absent.
fn signed_usd(v: &Option<String>) -> String {
    let Some(raw) = v.as_deref() else {
        return "—".into();
    };
    let (sign, abs) = match raw.strip_prefix('-') {
        Some(abs) => ('-', abs),
        None => ('+', raw.strip_prefix('+').unwrap_or(raw)),
    };
    if abs.parse::<f64>().is_ok_and(|n| n == 0.0) {
        format!("${abs}")
    } else {
        format!("{sign}${abs}")
    }
}

/// A percentage with its sign (`+2.5%`), unsigned when it rounds to zero
/// (`0.0%`); `—` when absent.
fn signed_pct(v: Option<f64>) -> String {
    v.map(|p| {
        let r = (p * 10.0).round() / 10.0;
        if r == 0.0 {
            "0.0%".into()
        } else {
            format!("{r:+.1}%")
        }
    })
    .unwrap_or_else(|| "—".into())
}

async fn movers(ctx: &Ctx, s: &Surface, window: Option<String>) -> Result<()> {
    let mut q: Vec<(&str, String)> = Vec::new();
    push_opt(&mut q, "window", &window);
    let path = format!("{}/movers", s.base);
    let movers: CollectionMovers = ctx.client.get_json(&path, &q).await?;
    if ctx.printer.json {
        ctx.printer.json(&movers)?;
        return Ok(());
    }
    println!("as_of: {}", movers.as_of.as_deref().unwrap_or("—"));
    let windows = [
        ("day", &movers.day),
        ("week", &movers.week),
        ("month", &movers.month),
        ("year", &movers.year),
        ("two_year", &movers.two_year),
        ("three_year", &movers.three_year),
        ("all_time", &movers.all_time),
    ];
    for (name, list) in windows {
        if list.gainers.is_empty() && list.losers.is_empty() {
            continue;
        }
        println!("\n[{name}]");
        print_mover_rows("gainers", &list.gainers);
        print_mover_rows("losers", &list.losers);
    }
    Ok(())
}

/// One window's gainers or losers. The prices are for **one copy** of the finish
/// that moved most over the window — never quantity-weighted — so a row whose
/// prices are the foil's says so.
fn print_mover_rows(label: &str, movers: &[CollectionMover]) {
    if movers.is_empty() {
        return;
    }
    println!("  {label}:");
    for m in movers {
        let pct = signed_pct(m.change_pct);
        println!(
            "    {:<30} {} → {}  (Δ {} / {}){}",
            crate::output::truncate(&m.card.name, 30),
            m.price_prev,
            m.price_now,
            m.change_usd,
            pct,
            if m.foil { "  [foil]" } else { "" }
        );
    }
}

async fn import(
    ctx: &Ctx,
    s: &Surface,
    provider: Provider,
    source: String,
    mode: Mode,
    no_wait: bool,
) -> Result<()> {
    let body = serde_json::json!({
        "provider": provider.as_str(),
        "source": source,
        "mode": mode.as_str(),
    });
    let job: ImportJob = ctx
        .client
        .post_json(&format!("{}/import", s.base), body)
        .await?;
    ctx.printer.note(format!(
        "Enqueued import job {} ({}).",
        job.job_id, job.status
    ));
    if no_wait {
        if ctx.printer.json {
            ctx.printer.json(&job)?;
        }
        return Ok(());
    }
    let job = wait_for_job(ctx, s, job.job_id).await?;
    report_job(ctx, &job);
    Ok(())
}

async fn import_csv(ctx: &Ctx, s: &Surface, file: PathBuf, mode: Mode) -> Result<()> {
    let text = std::fs::read_to_string(&file)?;
    let path = format!("{}/import/csv", s.base);
    let summary: ImportSummary = ctx
        .client
        .post_text(
            &path,
            &[("mode", mode.as_str().to_string())],
            text,
            "text/csv",
        )
        .await?;
    print_summary(ctx, &summary);
    Ok(())
}

async fn import_text(ctx: &Ctx, s: &Surface, file: Option<PathBuf>, mode: Mode) -> Result<()> {
    // No path (or the conventional `-`) means "read the paste from stdin".
    let text = match file.as_deref() {
        Some(p) if p != std::path::Path::new("-") => std::fs::read_to_string(p)?,
        _ => std::io::read_to_string(std::io::stdin())?,
    };
    if text.trim().is_empty() {
        bail!("nothing to import (the pasted text was empty)");
    }
    let path = format!("{}/import/text", s.base);
    let summary: ImportSummary = ctx
        .client
        .post_text(
            &path,
            &[("mode", mode.as_str().to_string())],
            text,
            "text/plain",
        )
        .await?;
    print_summary(ctx, &summary);
    Ok(())
}

async fn fetch_job(ctx: &Ctx, s: &Surface, job_id: i64) -> Result<ImportJob> {
    let path = format!("{}/import/jobs/{}", s.base, job_id);
    ctx.client.get_json(&path, &[]).await
}

async fn wait_for_job(ctx: &Ctx, s: &Surface, job_id: i64) -> Result<ImportJob> {
    loop {
        let job = fetch_job(ctx, s, job_id).await?;
        match job.status.as_str() {
            "complete" | "error" => return Ok(job),
            _ => {
                if !ctx.printer.json {
                    let progress = job
                        .progress
                        .as_ref()
                        .map(|p| match p.total {
                            Some(t) => format!(" {}/{}", p.fetched, t),
                            None => format!(" {} fetched", p.fetched),
                        })
                        .unwrap_or_default();
                    println!("  {}{progress}…", job.status);
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn report_job(ctx: &Ctx, job: &ImportJob) {
    if ctx.printer.json {
        let _ = ctx.printer.json(job);
        return;
    }
    match job.status.as_str() {
        "complete" => {
            if let Some(summary) = &job.summary {
                print_summary(ctx, summary);
            } else {
                println!("Job {} complete.", job.job_id);
            }
        }
        "error" => {
            println!(
                "Job {} failed: {}",
                job.job_id,
                job.error.as_deref().unwrap_or("unknown error")
            );
        }
        other => println!("Job {} status: {other}", job.job_id),
    }
}

fn print_summary(ctx: &Ctx, s: &ImportSummary) {
    if ctx.printer.json {
        let _ = ctx.printer.json(s);
        return;
    }
    println!("Import ({} / {}):", s.provider, s.mode);
    println!("  rows fetched   : {}", s.total_rows);
    println!("  distinct cards : {}", s.distinct_cards);
    println!("  matched        : {}", s.matched_cards);
    println!("  unmatched      : {}", s.unmatched_cards);
    println!("  regular copies : {}", s.regular_copies);
    println!("  foil copies    : {}", s.foil_copies);
    if s.removed_cards > 0 {
        println!("  removed        : {}", s.removed_cards);
    }
    if !s.unmatched_sample.is_empty() {
        println!("  unmatched e.g. : {}", s.unmatched_sample.join(", "));
    }
}

async fn export(
    ctx: &Ctx,
    s: &Surface,
    format: ExportFormat,
    output: Option<PathBuf>,
) -> Result<()> {
    let path = format!("{}/export", s.base);
    let csv = ctx
        .client
        .get_text(&path, &[("format", format.as_str().to_string())])
        .await?;
    match output {
        Some(p) => {
            std::fs::write(&p, csv.as_bytes())?;
            ctx.printer
                .note(format!("Wrote collection to {}.", p.display()));
        }
        None => print!("{csv}"),
    }
    Ok(())
}

async fn visibility(ctx: &Ctx, s: &Surface, cmd: VisibilityCommand) -> Result<()> {
    let path = format!("{}/visibility", s.base);
    match cmd {
        VisibilityCommand::Show => {
            let v: CollectionVisibility = ctx.client.get_json(&path, &[]).await?;
            if ctx.printer.json {
                ctx.printer.json(&v)?;
            } else {
                println!("public          : {}", v.public);
                println!("show_value_chart: {}", v.show_value_chart);
                println!("show_movers     : {}", v.show_movers);
                println!(
                    "handle          : {}",
                    v.handle.as_deref().unwrap_or("(none)")
                );
            }
        }
        VisibilityCommand::Set {
            public,
            value_chart,
            movers,
        } => {
            if public.is_none() && value_chart.is_none() && movers.is_none() {
                bail!("provide at least one of --public / --value-chart / --movers");
            }
            let body = serde_json::json!({
                "public": public,
                "show_value_chart": value_chart,
                "show_movers": movers,
            });
            let v: CollectionVisibility = ctx.client.put_json(&path, body).await?;
            if ctx.printer.json {
                ctx.printer.json(&v)?;
            } else {
                println!(
                    "public: {}  ·  handle: {}",
                    v.public,
                    v.handle.as_deref().unwrap_or("(none)")
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<CollectionCommand, clap::Error> {
        let argv = ["tcglense", "collection", "mtg"];
        let cli = Cli::try_parse_from(argv.iter().chain(args).copied())?;
        match cli.command {
            Some(Command::Collection(a)) => Ok(a.command),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn adjust_takes_negative_deltas() {
        match parse(&["adjust", "abc", "--qty", "-1", "--foil", "2"]).unwrap() {
            CollectionCommand::Adjust { card_id, qty, foil } => {
                assert_eq!((card_id.as_str(), qty, foil), ("abc", -1, 2));
            }
            other => panic!("{other:?}"),
        }
        match parse(&["adjust", "abc", "--foil", "-3"]).unwrap() {
            CollectionCommand::Adjust { qty, foil, .. } => assert_eq!((qty, foil), (0, -3)),
            other => panic!("{other:?}"),
        }
        // A delta outside the wire's int32 is refused before any request.
        assert!(parse(&["adjust", "abc", "--qty", "3000000000"]).is_err());
    }

    #[test]
    fn value_change_window_is_optional() {
        match parse(&["value-change"]).unwrap() {
            CollectionCommand::ValueChange { window } => assert_eq!(window, None),
            other => panic!("{other:?}"),
        }
        match parse(&["value-change", "--window", "all_time"]).unwrap() {
            CollectionCommand::ValueChange { window } => {
                assert_eq!(window.as_deref(), Some("all_time"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn value_change_decodes_all_null_figures() {
        let all_null = serde_json::json!({
            "as_of": null, "value_usd": null, "previous_usd": null,
            "change_usd": null, "change_pct": null
        });
        // Explicit nulls and omitted keys both decode as "no figure".
        let wire = serde_json::json!({
            "window": "week", "cards": all_null.clone(), "sealed": {}, "total": all_null
        });
        let vc: CollectionValueChange = serde_json::from_value(wire).unwrap();
        assert_eq!(vc.window, "week");
        assert!(vc.cards.is_empty() && vc.sealed.is_empty() && vc.total.is_empty());
    }

    #[test]
    fn value_change_decodes_populated_figures() {
        let wire = serde_json::json!({
            "window": "month",
            "cards": {
                "as_of": "2026-12-08", "value_usd": "120.00", "previous_usd": "123.50",
                "change_usd": "-3.50", "change_pct": -2.834
            },
            "sealed": { "as_of": "2026-12-07", "value_usd": "40.00",
                        "previous_usd": null, "change_usd": null, "change_pct": null },
            "total": { "as_of": "2026-12-08", "value_usd": "160.00", "previous_usd": "163.50",
                       "change_usd": "-3.50", "change_pct": -2.14 }
        });
        let vc: CollectionValueChange = serde_json::from_value(wire).unwrap();
        assert_eq!(vc.cards.change_usd.as_deref(), Some("-3.50"));
        assert_eq!(vc.cards.change_pct, Some(-2.834));
        assert!(!vc.sealed.is_empty());
        assert_eq!(vc.sealed.change_usd, None);
        // `--json` re-serialises every field, nulls included.
        let out = serde_json::to_value(&vc).unwrap();
        assert_eq!(out["sealed"]["change_pct"], serde_json::Value::Null);
        assert_eq!(out["total"]["previous_usd"], "163.50");
    }

    #[test]
    fn signed_usd_shows_the_direction() {
        assert_eq!(signed_usd(&Some("3.50".into())), "+$3.50");
        assert_eq!(signed_usd(&Some("-3.50".into())), "-$3.50");
        assert_eq!(signed_usd(&Some("0.00".into())), "$0.00");
        assert_eq!(signed_usd(&Some("-0.00".into())), "$0.00");
        assert_eq!(signed_usd(&None), "—");
        assert_eq!(signed_pct(Some(2.54)), "+2.5%");
        assert_eq!(signed_pct(Some(-10.0)), "-10.0%");
        assert_eq!(signed_pct(Some(0.0)), "0.0%");
        assert_eq!(signed_pct(Some(-0.04)), "0.0%");
        assert_eq!(signed_pct(None), "—");
    }
}
