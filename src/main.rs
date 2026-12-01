//! Capture — houdt bij wat je op je pc doet, met een ruisfilter ervoor.
//!
//! Zie `README.md` voor de opzet; de opnamelus zelf staat in `pipeline.rs` en
//! het filter in `filter/mod.rs`.

mod autostart;
mod browser;
mod capture;
mod com;
mod config;
mod embeddings;
mod filter;
mod lock;
mod logs;
mod ocr;
mod pipeline;
mod server;
mod ship;
mod ship_state;
mod store;
mod tray;
mod uia;

use anyhow::{Context, Result, anyhow};
use chrono::{Local, TimeZone};
use clap::{Parser, Subcommand};
use config::Config;
use std::io::IsTerminal;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use store::{Db, FrameStore, SearchQuery};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::PCWSTR;

#[derive(Parser)]
#[command(
    name = "capture",
    version,
    about = "Legt vast wat je op je pc doet: tekst via de accessibility-boom, \
             dan OCR, met beeld als laatste vangnet."
)]
struct Cli {
    /// Alternatief configuratiebestand.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Meer logregels (-v = debug, -vv = trace).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Welke opdracht; zonder opdracht start Capture de opname, zodat een
    /// dubbelklik op capture.exe gewoon werkt.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start de opname (standaard met webinterface, tray-icoon en zonder consolevenster).
    Start {
        /// Draai alleen de opname, zonder webserver.
        #[arg(long)]
        no_server: bool,
        /// Toon een systemtray-icoon. Legacy-vlag: staat standaard aan, zie --no-tray.
        #[arg(long)]
        tray: bool,
        /// Geen systemtray-icoon tonen (standaard staat het aan).
        #[arg(long, conflicts_with = "tray")]
        no_tray: bool,
        /// Maak het proces los van de console: geen venster en geen taakbalkknop.
        /// Legacy-vlag: staat standaard aan, zie --show-console. Je eigen terminal
        /// blijft staan maar kan veilig dicht: Capture draait door via het tray-icoon.
        #[arg(long)]
        hide_console: bool,
        /// Houd het consolevenster zichtbaar (standaard wordt het verborgen).
        #[arg(long, conflicts_with = "hide_console")]
        show_console: bool,
    },
    /// Alleen de webinterface, zonder op te nemen.
    Serve,
    /// Zoek in wat er is vastgelegd.
    Search {
        /// Zoekterm; laat leeg om simpelweg het nieuwste te zien.
        query: Vec<String>,
        /// Beperk tot één app, bv. `code` of `chrome`.
        #[arg(long)]
        app: Option<String>,
        /// `text` of `image`.
        #[arg(long)]
        kind: Option<String>,
        /// Hoe ver terug, bv. `2h`, `7d`, `30m`.
        #[arg(long, default_value = "7d")]
        since: String,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        /// Toon de volledige tekst in plaats van een fragment.
        #[arg(long)]
        full: bool,
        /// Gebruik semantische (embedding) zoek in plaats van exact FTS5.
        #[arg(long)]
        semantic: bool,
        /// Geef alleen machineleesbare JSON terug.
        #[arg(long)]
        json: bool,
    },
    /// Samenvatting van wat er is vastgelegd en weggefilterd.
    Stats {
        #[arg(long, default_value = "7d")]
        since: String,
        /// Geef alleen machineleesbare JSON terug.
        #[arg(long)]
        json: bool,
    },
    /// Ruim oude gegevens op volgens het retentiebeleid.
    Purge {
        /// Verwijder captures ouder dan dit (standaard: uit de config).
        #[arg(long)]
        older_than: Option<String>,
        /// Verwijder alleen de afbeeldingen ouder dan dit; tekst blijft.
        #[arg(long)]
        frames_older_than: Option<String>,
        /// Zonder deze vlag wordt alleen getoond wát er zou verdwijnen.
        #[arg(long)]
        yes: bool,
        /// Comprimeer de database na afloop.
        #[arg(long)]
        vacuum: bool,
    },
    /// Controleer of alles werkt: OCR, schermen, database, opslag.
    Doctor,
    /// Toon of maak het configuratiebestand.
    Config {
        /// Schrijf een configuratiebestand met alle defaults.
        #[arg(long)]
        init: bool,
    },
    /// Semantische embedding index (lokaal, optioneel).
    Embeddings {
        #[command(subcommand)]
        action: EmbeddingsCommand,
    },
    /// Automatisch opstarten bij het inloggen (met systemtray-icoon).
    Autostart {
        #[command(subcommand)]
        action: AutostartCommand,
    },
    /// Beheer de uitsluitingslijst (apps, vensters en domeinen die nooit worden vastgelegd).
    Exclude {
        #[command(subcommand)]
        action: ExcludeCommand,
    },
}

impl Command {
    /// Korte naam voor het logbestand; bewust zonder argumenten.
    fn naam(&self) -> &'static str {
        match self {
            Command::Start { .. } => "start",
            Command::Serve => "serve",
            Command::Search { .. } => "search",
            Command::Stats { .. } => "stats",
            Command::Purge { .. } => "purge",
            Command::Doctor => "doctor",
            Command::Config { .. } => "config",
            Command::Embeddings { .. } => "embeddings",
            Command::Autostart { .. } => "autostart",
            Command::Exclude { .. } => "exclude",
        }
    }
}

#[derive(Subcommand)]
enum ExcludeCommand {
    /// Toon alles wat is uitgesloten, ook wat Capture zelf leerde.
    List,
    /// Sluit iets uit: een app (`slack`), een domein (`mijnbank.nl`) of een venster (`app::titel`).
    Add {
        #[arg(value_parser = ["app", "domain", "window"])]
        kind: String,
        key: String,
    },
    /// Haal een uitsluiting weg. Capture doet dit nooit zelf: uitsluiten is sticky.
    Remove {
        #[arg(value_parser = ["app", "domain", "window"])]
        kind: String,
        key: String,
    },
}

#[derive(Subcommand)]
enum AutostartCommand {
    /// Zet automatisch opstarten aan.
    Enable,
    /// Zet automatisch opstarten uit.
    Disable,
    /// Toon of het aan of uit staat.
    Status,
}

#[derive(Subcommand)]
enum EmbeddingsCommand {
    /// Toon status van de semantische index.
    Status,
    /// Herbouw de index uit SQLite (deterministisch, hervatbaar).
    Rebuild {
        /// Hoe ver terug herbouwen (default: alles).
        #[arg(long, default_value = "45d")]
        since: String,
        /// Max captures in één run (0 = alles).
        #[arg(long, default_value_t = 0)]
        limit: i64,
    },
    /// Verwijder oude semantische documenten.
    Purge {
        /// Verwijder documenten ouder dan dit.
        #[arg(long)]
        older_than: Option<String>,
        #[arg(long)]
        yes: bool,
    },
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    // Zo vroeg mogelijk: vóór clap, vóór de config en vóór de console
    // verdwijnt. Zonder terminal (autostart) is dit het enige spoor dat een
    // crash achterlaat.
    let _ = logs::init_file_log();
    logs::install_panic_hook();
    logs::startup("begin");
    let result = run().await;
    match &result {
        Ok(()) => logs::startup("einde"),
        Err(e) => {
            // `{e:#}` houdt de anyhow-context vast: welke fase faalde en waarom.
            let fout = format!("{e:#}");
            logs::startup(&format!("afgebroken: {fout}"));
            tracing::error!(fout = %fout, "afgebroken");
        }
    }
    result
}

/// De eigenlijke start, zodat `main` élke uitkomst in het logbestand kan
/// vastleggen — ook wanneer hij met een fout terugkeert.
async fn run() -> Result<()> {
    // Moet vóór alle andere Win32-aanroepen: zonder dit geeft Windows
    // gevirtualiseerde venstercoördinaten terug op schermen met schaling
    // ≠100%, die niet meer overeenkomen met de fysieke pixels van een
    // screenshot — precies wat het bijsnijden op vensterranden (pipeline.rs)
    // nodig heeft om kloppend te zijn.
    let _ = unsafe {
        windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    };
    logs::startup("dpi-bewustzijn gezet");

    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            // --help, --version en parseerfouten verlaten het proces hier;
            // zonder deze regel lijkt zo'n korte sessie op een crash.
            logs::startup(&format!("einde (clap: {:?})", e.kind()));
            e.exit();
        }
    };
    // Zonder subcommando starten we de opname: een dubbelklik op
    // capture.exe hoort gewoon te werken, niet met een usage-melding te
    // eindigen.
    let impliciet_start = cli.command.is_none();
    let command = cli.command.unwrap_or(Command::Start {
        no_server: false,
        tray: false,
        no_tray: false,
        hide_console: false,
        show_console: false,
    });

    // Alleen de opdrachtnaam: argumenten kunnen zoektermen met persoonlijke
    // inhoud bevatten en horen niet in een logbestand.
    logs::startup(&format!(
        "opdracht: {}{}",
        command.naam(),
        if impliciet_start {
            " (zonder subcommando)"
        } else {
            ""
        }
    ));

    let log_buffer = logs::LogBuffer::new();
    let niveau = init_logging(cli.verbose, &log_buffer);
    logs::startup(&format!("logging actief (niveau {niveau})"));

    // Eenmalig: oude `Chronicle`-opstartregistratie omzetten naar `Capture`.
    autostart::migrate_legacy();
    logs::startup("autostart-migratie klaar");

    logs::startup("config laden");
    let (mut cfg, cfg_path) = Config::load(cli.config.as_deref())?;
    if cfg_path.exists() {
        logs::startup(&format!("config geladen: {}", cfg_path.display()));
    } else {
        // Geen bestand is geen fout: dan gelden de defaults. Wel eerlijk
        // loggen, anders lijkt het of er iets geladen is wat niet bestaat.
        logs::startup(&format!(
            "geen configbestand, standaardwaarden actief: {}",
            cfg_path.display()
        ));
    }

    // Herstelt de shipper als `[ship]` uit de config verdwenen is (upgrade,
    // herinstallatie) maar hij daarvoor aantoonbaar aan stond. Faalt dit, dan
    // blijft de config leidend — nooit een reden om niet op te nemen.
    match ship_state::resume(&mut cfg, &cfg_path) {
        Ok(ship_state::Origin::State) => {
            logs::startup("shipper hervat uit ship_state.json (geen [ship]-sectie in de config)")
        }
        Ok(_) => {}
        Err(e) => logs::startup(&format!("scheepsstand negeren: {e:#}")),
    }
    if cfg.ship.enabled && cfg.ship.resolved_token().is_none() {
        logs::startup("LET OP: shipper aan maar geen token — Foundation weigert alles");
    }

    match command {
        Command::Start {
            no_server,
            tray,
            no_tray,
            hide_console,
            show_console,
        } => {
            // Tray en een losgekoppelde console zijn de standaard: Capture hoort op
            // de achtergrond te leven, met het icoon als bediening en de
            // webinterface als status. `--tray`/`--hide-console` bestaan nog
            // zodat oude scripts en autostart-opdrachten blijven werken.
            let (tray, hide_console) =
                resolve_start_flags(tray, no_tray, hide_console, show_console);
            cmd_start(cfg, no_server, tray, hide_console, log_buffer).await
        }
        Command::Serve => cmd_serve(cfg, log_buffer).await,
        Command::Search {
            query,
            app,
            kind,
            since,
            limit,
            full,
            semantic,
            json,
        } => {
            if semantic {
                cmd_search_semantic(cfg, query.join(" "), app, &since, limit, json).await
            } else {
                cmd_search(
                    cfg,
                    query.join(" "),
                    app,
                    kind,
                    &since,
                    limit,
                    SearchOutput { full, json },
                )
            }
        }
        Command::Stats { since, json } => cmd_stats(cfg, &since, json),
        Command::Purge {
            older_than,
            frames_older_than,
            yes,
            vacuum,
        } => cmd_purge(cfg, older_than, frames_older_than, yes, vacuum).await,
        Command::Doctor => cmd_doctor(cfg, &cfg_path),
        Command::Config { init } => cmd_config(cfg, &cfg_path, init),
        Command::Embeddings { action } => match action {
            EmbeddingsCommand::Status => cmd_embeddings_status(cfg).await,
            EmbeddingsCommand::Rebuild { since, limit } => {
                cmd_embeddings_rebuild(cfg, &since, limit).await
            }
            EmbeddingsCommand::Purge { older_than, yes } => {
                cmd_embeddings_purge(cfg, older_than, yes).await
            }
        },
        Command::Autostart { action } => cmd_autostart(action),
        Command::Exclude { action } => cmd_exclude(cfg, action),
    }
}

fn init_logging(verbose: u8, buffer: &logs::LogBuffer) -> tracing::Level {
    let level = match verbose {
        0 => tracing::Level::INFO,
        1 => tracing::Level::DEBUG,
        _ => tracing::Level::TRACE,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(logs::TeeWriter::new(buffer.clone()))
        .init();
    level
}

/// Koppelt het proces los van de console. Daarna bezit Capture geen enkel
/// consolevenster meer — dus ook geen knop in de taakbalk — waar verbergen
/// (`ShowWindow`) onder Windows Terminal het verkeerde (of geen) venster
/// raakt. Het tray-icoon blijft de bediening en de status staat in de
/// webinterface (`/api/status`); logregels gaan ondertussen door naar de
/// logbuffer voor `/api/logs` (stderr is na dit punt ongeldig, zie `logs.rs`).
///
/// Start je vanuit een eigen terminal, dan blijft die zelf staan (hij wacht
/// op het proces) maar kun je hem veilig sluiten: Capture draait door.
///
/// `FreeConsole` geeft de handle-nummers van stdout/stderr vrij. Zonder
/// tegenmaatregel krijgt het eerstvolgende bestand dat Capture opent — het
/// lockbestand of de database — zo'n nummer, en belandt elke volgende
/// `stderr`-write van tracing ín dat bestand. Zo raakten `capture.lock` (en in
/// eerdere opstellingen de database) gevuld met logregels en raakte het
/// databaseschema beschadigd. We wijzen stdout/stderr daarom direct naar `NUL`
/// vóórdat er nog maar iets geopend wordt.
fn detach_console() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        FreeConsole, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    unsafe {
        let _ = FreeConsole();
    }
    // Het NUL-apparaat als sink voor alles wat het proces hierna nog naar
    // stdout/stderr schrijft. De handle moet het proces overleven: we lekken
    // hem bewust (één handle, voor de hele looptijd).
    if let Ok(nul) = std::fs::OpenOptions::new().write(true).open("NUL") {
        let handle = HANDLE(nul.as_raw_handle());
        unsafe {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
            let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
        }
        std::mem::forget(nul);
    }
}

/// Tray en een losgekoppelde console staan standaard aan; expliciet uitzetten wint.
/// `--tray` en `--no-tray` (en hun console-tegenhangers) sluiten elkaar uit
/// via `conflicts_with`, dus dit is nooit tegenstrijdig.
fn resolve_start_flags(
    tray: bool,
    no_tray: bool,
    hide_console: bool,
    show_console: bool,
) -> (bool, bool) {
    (tray || !no_tray, hide_console || !show_console)
}

/// Opent database en frame-opslag op basis van de config.
fn open_store(cfg: &Config) -> Result<(Arc<Db>, Arc<FrameStore>)> {
    let db = Arc::new(Db::open(&cfg.db_path()?)?);
    let frames = Arc::new(FrameStore::new(
        cfg.frames_dir()?,
        cfg.storage.frame_quality,
        cfg.storage.frame_max_width,
    ));
    Ok((db, frames))
}

async fn cmd_start(
    cfg: Config,
    no_server: bool,
    tray: bool,
    hide_console: bool,
    log_buffer: logs::LogBuffer,
) -> Result<()> {
    if hide_console {
        detach_console();
        logs::startup("console losgekoppeld");
    }
    // Moet vóór `open_store` gebeuren: twee `start`-instanties die allebei
    // hun eigen migratie/WAL-initialisatie op dezelfde database doen, is
    // precies wat de database eerder corrumpeerde (zie `lock.rs`).
    let _lock = lock::InstanceLock::acquire(&cfg.lock_path()?)?;
    logs::startup("instantie-lock verkregen");

    let (db, frames) = open_store(&cfg)?;
    logs::startup(&format!(
        "database en frames open: {}",
        cfg.db_path()?.display()
    ));

    // Gedeelde momentopname voor de webinterface (`/api/status`): alles wat
    // je anders in de terminal zou aflezen.
    let shared_status = Arc::new(RwLock::new(server::SystemStatus::new(&cfg, true)));
    server::set_console_hidden(&shared_status, hide_console);

    // Wachtrij zichtbaar maken: "shipper uit" is anders niet te onderscheiden
    // van "shipper uit terwijl er een week aan werk ligt" (2026-12-01).
    if let Ok(Some(cursor)) = db.load_ship_cursor() {
        let backlog = db.count_unshipped_text(cursor).unwrap_or(0);
        server::set_ship_backlog(&shared_status, backlog);
        if backlog > 0 {
            logs::startup(&format!("{backlog} captures wachten op Foundation"));
            if !cfg.ship.enabled {
                tracing::warn!(
                    wachtrij = backlog,
                    "shipper staat uit terwijl er onverzonden captures zijn; zet [ship] enabled = true in de config"
                );
            }
        }
    }

    // Bouw server state mét embeddings store (optioneel) voor API.
    let embeddings_store = if cfg.embeddings.enabled {
        logs::startup("embeddings-store bouwen");
        Some(embeddings::make_store(&cfg))
    } else {
        None
    };
    let embeddings_provider = if cfg.embeddings.enabled {
        // Dit laadt (of downloadt) een fastembed-model en start ONNX; een
        // crash hier wijst naar de embeddings-kant, niet naar de opname.
        logs::startup("embeddings-model laden");
        Some(embeddings::make_provider(&cfg).await)
    } else {
        None
    };
    logs::startup(&format!(
        "embeddings {}",
        if cfg.embeddings.enabled {
            "geladen"
        } else {
            "uit"
        }
    ));

    if !no_server && cfg.server.enabled {
        let state = server::AppState {
            db: Arc::clone(&db),
            frames: Arc::clone(&frames),
            embeddings_store: embeddings_store.clone(),
            embeddings_provider: embeddings_provider.clone(),
            status: Arc::clone(&shared_status),
            logs: log_buffer.clone(),
        };
        match server::serve(state, &cfg.server.bind, cfg.server.port).await {
            Ok(addr) => {
                tracing::info!("webinterface op http://{addr}");
                logs::startup(&format!("webinterface op http://{addr}"));
            }
            Err(e) => {
                tracing::error!(error = %e, "webserver kon niet starten");
                logs::startup(&format!("webserver kon niet starten: {e:#}"));
            }
        }
    }

    // Start async semantic indexer (indien enabled) — faalt nooit capture.
    // Deel store/provider met server zodat beide dezelfde vector index zien (cruciaal voor InMemory).
    let indexer_handle = if cfg.embeddings.enabled {
        let store = embeddings_store.clone().expect("enabled");
        let provider = embeddings_provider.clone().expect("enabled");
        let indexer = embeddings::Indexer::new(cfg.clone(), Arc::clone(&db), store, provider);
        let (idx_tx, idx_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            if let Err(e) = indexer.run(idx_rx).await {
                tracing::warn!(error = %e, "embeddings indexer gestopt met fout");
            }
        });
        logs::startup("embeddings-indexer gestart");
        Some((handle, idx_tx))
    } else {
        None
    };

    let dashboard_url = format!("http://{}:{}", cfg.server.bind, cfg.server.port);
    let (tx, rx) = tokio::sync::watch::channel(false);

    // De bridge draait los van `--no-server`: de extensie heeft hem nodig, ook
    // als je de webinterface niet wilt.
    let browser_state = if cfg.browser.enabled {
        logs::startup("browser-bridge starten");
        let state = Arc::new(browser::BrowserState::default());
        match browser::serve(Arc::clone(&state), cfg.browser.port).await {
            Ok(addr) => {
                tracing::info!("browser-bridge op http://{addr}");
                server::set_browser_running(&shared_status, true);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    poort = cfg.browser.port,
                    "browser-bridge kon niet starten (draait er nog een oude CodexCapture-agent?); domeinuitsluiting werkt niet"
                );
                server::set_browser_running(&shared_status, false);
            }
        }
        Some(state)
    } else {
        None
    };

    let shipper_handle = cfg.ship.enabled.then(|| {
        logs::startup("shipper gestart");
        tokio::spawn(ship::run(
            cfg.ship.clone(),
            Arc::clone(&db),
            rx.clone(),
            Some(Arc::clone(&shared_status)),
        ))
    });

    logs::startup("pipeline bouwen");
    let mut pipeline = pipeline::Pipeline::new(cfg, Arc::clone(&db), Arc::clone(&frames))?;
    pipeline.attach_status(Arc::clone(&shared_status));
    server::set_pipeline_info(
        &shared_status,
        pipeline.uia_active(),
        pipeline.ocr_language(),
        pipeline.monitors(),
    );
    if let Some(state) = browser_state {
        pipeline.attach_browser(state);
    }
    tracing::info!(schermen = %pipeline.monitors(), "opname gestart — Ctrl+C om te stoppen");
    logs::startup(&format!("pipeline klaar: {}", pipeline.monitors()));

    let ctrlc_tx = tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = ctrlc_tx.send(true);
        }
    });

    if tray {
        let status = tray::spawn(dashboard_url, tx);
        pipeline.attach_tray(status);
    }

    // Een harde crash (heap-corruptie) geeft geen panic en geen exit-regel.
    // Deze ene regel maakt achteraf het verschil tussen "viel na 20 s om" en
    // "draaide door": hij komt alleen als het proces de eerste minuut haalt.
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        logs::startup("60 s na start — draait nog");
    });

    logs::startup("opnamelus begint");
    let res = pipeline.run(rx).await;
    match &res {
        Ok(()) => logs::startup("opnamelus gestopt"),
        Err(e) => logs::startup(&format!("opnamelus gestopt met fout: {e:#}")),
    }

    if let Some(handle) = shipper_handle {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
    }

    // Shutdown indexer netjes.
    if let Some((handle, idx_tx)) = indexer_handle {
        let _ = idx_tx.send(true);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
    }

    res
}

async fn cmd_serve(cfg: Config, log_buffer: logs::LogBuffer) -> Result<()> {
    let (db, frames) = open_store(&cfg)?;
    logs::startup("serve: database en frames open");
    let embeddings_store = if cfg.embeddings.enabled {
        Some(embeddings::make_store(&cfg))
    } else {
        None
    };
    let embeddings_provider = if cfg.embeddings.enabled {
        logs::startup("serve: embeddings-model laden");
        Some(embeddings::make_provider(&cfg).await)
    } else {
        None
    };
    let state = server::AppState {
        db,
        frames,
        embeddings_store,
        embeddings_provider,
        // Alleen de webinterface: er draait geen opname, dus de status
        // blijft op de config-waarden (uia_active=false, geen schermen).
        status: Arc::new(RwLock::new(server::SystemStatus::new(&cfg, false))),
        logs: log_buffer,
    };
    let addr = server::serve(state, &cfg.server.bind, cfg.server.port).await?;
    logs::startup(&format!("serve: webinterface op http://{addr}"));
    println!("Webinterface draait op http://{addr} — Ctrl+C om te stoppen.");
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[derive(Clone, Copy)]
struct SearchOutput {
    full: bool,
    json: bool,
}

fn cmd_search(
    cfg: Config,
    query: String,
    app: Option<String>,
    kind: Option<String>,
    since: &str,
    limit: i64,
    output: SearchOutput,
) -> Result<()> {
    let SearchOutput { full, json } = output;
    let (db, _frames) = open_store(&cfg)?;
    let from = Local::now().timestamp() - parse_duration(since)?;
    let query_text = query.clone();
    let app_filter = app.clone();
    let kind_filter = kind.clone();

    let hits = db.search(&SearchQuery {
        text: query,
        app,
        kind,
        from: Some(from),
        to: None,
        limit,
        offset: 0,
    })?;

    if json {
        let results = hits
            .iter()
            .map(|hit| {
                let mut value = serde_json::to_value(hit)?;
                if full {
                    let full_text = db
                        .capture(hit.id)?
                        .map(|capture| capture.text)
                        .unwrap_or_default();
                    value
                        .as_object_mut()
                        .expect("SearchHit serialiseert als object")
                        .insert("full_text".into(), serde_json::Value::String(full_text));
                }
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        print_json(&serde_json::json!({
            "query": query_text,
            "app": app_filter,
            "kind": kind_filter,
            "since": since,
            "count": results.len(),
            "results": results,
        }))?;
        return Ok(());
    }

    if hits.is_empty() {
        println!("Niets gevonden.");
        return Ok(());
    }

    let color = std::io::stdout().is_terminal();
    for hit in &hits {
        let when = Local
            .timestamp_opt(hit.ts, 0)
            .single()
            .map(|t| t.format("%d-%m %H:%M").to_string())
            .unwrap_or_default();
        let soort = if hit.kind == "image" {
            "beeld".to_string()
        } else {
            format!("tekst/{}", hit.source)
        };

        println!(
            "\n{when}  {}  [{soort}]  {}",
            hit.app,
            truncate(&hit.title, 60)
        );

        let body = if full {
            db.capture(hit.id)?.map(|c| c.text).unwrap_or_default()
        } else {
            hit.snippet.clone()
        };
        println!("  {}", markeer(&body, color).replace('\n', "\n  "));
        println!(
            "  \u{2192} http://{}:{}/#{}",
            cfg.server.bind, cfg.server.port, hit.id
        );
    }
    println!("\n{} resultaten.", hits.len());
    Ok(())
}

fn cmd_stats(cfg: Config, since: &str, json: bool) -> Result<()> {
    let (db, frames) = open_store(&cfg)?;
    let now = Local::now().timestamp();
    let from = now - parse_duration(since)?;
    let s = db.stats(from, now)?;
    let frame_disk_usage_bytes = frames.disk_usage();

    if json {
        print_json(&serde_json::json!({
            "period": { "since": since, "from": from, "to": now },
            "frame_disk_usage_bytes": frame_disk_usage_bytes,
            "stats": s,
        }))?;
        return Ok(());
    }

    println!("Periode          laatste {since}");
    println!("Vastgelegd       {}", s.captures);
    println!("  via uia        {}", s.uia_captures);
    println!("  via ocr        {}", s.ocr_captures);
    println!("  beeld-fallback {}", s.image_captures);
    if s.text_captures > 0 {
        println!(
            "  uia-aandeel    {:.0}% van de tekst kwam uit de accessibility-boom",
            100.0 * s.uia_captures as f64 / s.text_captures as f64
        );
    }
    println!("Vensters         {}", s.segments);
    println!("Apps             {}", s.apps);
    println!("Tekst            {} tekens geïndexeerd", s.total_chars);
    println!(
        "Frames           {} bestanden, {:.1} MB",
        s.frames_on_disk,
        frame_disk_usage_bytes as f64 / 1_048_576.0
    );

    if let (Some(first), Some(last)) = (s.first_ts, s.last_ts) {
        println!("Bereik           {} tot {}", fmt_ts(first), fmt_ts(last));
    }

    if !s.top_apps.is_empty() {
        println!("\nMeeste captures:");
        for (app, n) in &s.top_apps {
            println!("  {n:>6}  {app}");
        }
    }

    if !s.skipped.is_empty() {
        println!("\nRuisfilter (sinds het begin):");
        let total: i64 = s.skipped.iter().map(|(_, n)| n).sum();
        for (reason, n) in &s.skipped {
            println!("  {n:>6}  {reason}");
        }
        println!("  {total:>6}  totaal overgeslagen");
    }
    Ok(())
}

async fn cmd_purge(
    cfg: Config,
    older_than: Option<String>,
    frames_older_than: Option<String>,
    yes: bool,
    vacuum: bool,
) -> Result<()> {
    let (db, frames) = open_store(&cfg)?;
    let now = Local::now().timestamp();

    let captures_before = match &older_than {
        Some(spec) => Some(now - parse_duration(spec)?),
        None if cfg.storage.retention_days > 0 => {
            Some(now - cfg.storage.retention_days as i64 * 86_400)
        }
        None => None,
    };
    let frames_before = match &frames_older_than {
        Some(spec) => Some(now - parse_duration(spec)?),
        None if cfg.storage.frame_retention_days > 0 => {
            Some(now - cfg.storage.frame_retention_days as i64 * 86_400)
        }
        None => None,
    };

    if captures_before.is_none() && frames_before.is_none() {
        println!("Geen retentie ingesteld; er valt niets op te ruimen.");
        return Ok(());
    }

    let (n_captures, n_frames) = db.purge_preview(captures_before, frames_before)?;

    if !yes {
        println!("Dit zou verdwijnen:");
        if let Some(cutoff) = captures_before {
            println!("  {n_captures} captures van vóór {}", fmt_ts(cutoff));
        }
        if let Some(cutoff) = frames_before {
            println!(
                "  {n_frames} afbeeldingen van vóór {} (tekst blijft)",
                fmt_ts(cutoff)
            );
        }
        println!("\nVoeg --yes toe om het echt te doen.");
        return Ok(());
    }

    let report = db.purge(captures_before, frames_before)?;
    let mut verwijderd = 0;
    for path in &report.frame_paths {
        if frames.delete(path).is_ok() {
            verwijderd += 1;
        }
    }
    frames.prune_empty_dirs();

    println!(
        "{} captures verwijderd, {} afbeeldingen van schijf.",
        report.captures_deleted, verwijderd
    );

    // Ook semantische documenten opruimen volgens zelfde cutoff.
    if cfg.embeddings.enabled {
        if let Some(cutoff) = captures_before {
            let store = embeddings::make_store(&cfg);
            match store.delete_before(cutoff).await {
                Ok(n) if n > 0 => println!("{n} semantische documenten verwijderd."),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "semantic purge faalde — PG unavailable?"),
            }
        }
    }

    if vacuum {
        db.vacuum()?;
        println!("Database gecomprimeerd.");
    }
    Ok(())
}

fn cmd_doctor(cfg: Config, cfg_path: &std::path::Path) -> Result<()> {
    println!("Config           {}", cfg_path.display());
    if !cfg_path.exists() {
        println!("                 (bestaat niet; defaults zijn actief)");
    }

    let data_dir = cfg.resolved_data_dir()?;
    println!("Datamap          {}", data_dir.display());

    match logs::log_path() {
        Some(pad) => {
            let grootte = std::fs::metadata(&pad).map(|m| m.len()).unwrap_or(0);
            println!(
                "Logbestand       {} ({:.1} KB)",
                pad.display(),
                grootte as f64 / 1024.0
            );
        }
        None => println!("Logbestand       (geen schrijfbare map gevonden)"),
    }

    let db_path = cfg.db_path()?;
    let db_size = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
    println!(
        "Database         {} ({:.1} MB)",
        db_path.display(),
        db_size as f64 / 1_048_576.0
    );

    let db = match Db::open(&db_path) {
        Ok(db) => {
            println!("                 schema in orde, FTS5 beschikbaar");
            match db.integrity_check() {
                Ok(()) => println!("Integriteit       ok"),
                Err(e) => println!("  !! integriteit: {e}"),
            }
            Some(db)
        }
        Err(e) => {
            println!("  !! database:   {e}");
            None
        }
    };

    match disk_space(&data_dir) {
        Ok((available, total)) => println!(
            "Vrije ruimte     {:.1} GB beschikbaar van {:.1} GB",
            available as f64 / 1_000_000_000.0,
            total as f64 / 1_000_000_000.0
        ),
        Err(e) => println!("  !! opslag:     vrije ruimte niet uitleesbaar: {e}"),
    }

    println!();
    match capture::ScreenCapturer::new(&cfg.capture.monitor) {
        Ok(cap) => println!("Schermen         {}", cap.describe()),
        Err(e) => println!("  !! schermen:   {e}"),
    }

    match capture::foreground() {
        Some(w) => println!("Actief venster   {} — {}", w.exe, truncate(&w.title, 50)),
        None => println!("Actief venster   (geen)"),
    }
    println!("Inactief sinds   {} s", capture::idle_seconds());

    println!();
    let excluded = db
        .as_ref()
        .ok_or_else(|| anyhow!("database niet beschikbaar"))
        .and_then(|db| db.list_excluded())
        .map(|list| list.len());
    println!(
        "Uitsluitingen    {}",
        excluded.map_or_else(
            |e| format!("!! {e}"),
            |n| format!("{n} (zie `capture exclude list`)")
        )
    );
    println!(
        "Browser-bridge   {}",
        if cfg.browser.enabled {
            format!(
                "aan op 127.0.0.1:{} (extensie: browser-extension/)",
                cfg.browser.port
            )
        } else {
            "uit".to_string()
        }
    );
    println!(
        "Foundation       {}",
        if cfg.ship.enabled {
            format!(
                "aan → {} (token: {}{})",
                cfg.ship.endpoint,
                if cfg.ship.resolved_token().is_some() {
                    "ingesteld"
                } else {
                    "ONTBREEKT"
                },
                if cfg.ship.resumed_from_state {
                    ", hervat uit ship_state.json"
                } else {
                    ""
                }
            )
        } else {
            "uit (alles blijft lokaal)".to_string()
        }
    );
    if let Ok((db, _)) = open_store(&cfg) {
        if let Ok(Some(cursor)) = db.load_ship_cursor() {
            let backlog = db.count_unshipped_text(cursor).unwrap_or(0);
            if backlog > 0 {
                println!(
                    "                 {backlog} captures wachten nog op Foundation{}",
                    if cfg.ship.enabled {
                        ""
                    } else {
                        " — shipper staat uit!"
                    }
                );
            }
        }
    }

    println!();
    if let Err(e) = proef_uia(&cfg) {
        println!("  !! UIA:        {e}");
    }

    println!();
    match ocr::available_languages() {
        Ok(langs) if langs.is_empty() => {
            println!("  !! OCR:        geen taalpakketten met OCR gevonden");
        }
        Ok(langs) => println!("OCR-talen        {}", langs.join(", ")),
        Err(e) => println!("  !! OCR:        {e}"),
    }

    // De echte proef: één screenshot door de hele keten halen.
    print!("Proefopname      ");
    match proefopname(&cfg) {
        Ok(msg) => println!("{msg}"),
        Err(e) => println!("mislukt: {e}"),
    }

    Ok(())
}

/// Geeft vrije en totale ruimte terug voor het volume met de datamap.
fn disk_space(path: &std::path::Path) -> Result<(u64, u64)> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    let mut total = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut available),
            Some(&mut total),
            None,
        )?;
    }
    Ok((available, total))
}

/// Probeert UI Automation op elk open venster en rapporteert per app.
///
/// Dit beantwoordt de enige vraag die er bij UIA toe doet: welke van jóuw apps
/// vullen hun accessibility-boom, en welke laten je met OCR zitten?
fn proef_uia(cfg: &Config) -> Result<()> {
    if !cfg.uia.enabled {
        println!("UIA              uitgeschakeld in de config");
        return Ok(());
    }

    let reader = uia::reader::UiaReader::new(cfg.uia.max_elements)?;
    let mut windows_seen = capture::top_level_windows();

    // Eén regel per app; het grootste venster van een app is representatief.
    windows_seen.sort_by_key(|w| w.app_key());
    windows_seen.dedup_by(|a, b| a.app_key() == b.app_key());

    println!("UIA per app      (knopen = grootte van de accessibility-boom)");
    println!(
        "  {:<18} {:>7} {:>8} {:>6} {:>6}  oordeel",
        "app", "knopen", "tekens", "doc ms", "boom"
    );

    for window in windows_seen.iter().take(20) {
        let read = reader.read_window(windows::Win32::Foundation::HWND(
            window.hwnd as *mut core::ffi::c_void,
        ));

        let (elements, chars, doc_ms, tree_ms, oordeel) = match read {
            Ok(read) => {
                let cleaned = filter::text::normalize(&read.lines);
                let chars: usize = cleaned.iter().map(|l| l.chars().count()).sum();
                let oordeel = if chars >= cfg.uia.min_text_len {
                    // TextPattern is de rijkste bron: hele documenten in één keer.
                    if read.document_text {
                        "uia (met documenttekst)"
                    } else {
                        "uia"
                    }
                } else if read.elements <= 1 {
                    "lege boom -> ocr"
                } else {
                    "te weinig tekst -> ocr"
                };
                (
                    read.elements.to_string(),
                    chars.to_string(),
                    read.document_ms.to_string(),
                    read.tree_ms.to_string(),
                    oordeel,
                )
            }
            Err(_) => (
                "-".into(),
                "-".into(),
                "-".into(),
                "-".into(),
                "geen element -> ocr",
            ),
        };

        println!(
            "  {:<18} {elements:>7} {chars:>8} {doc_ms:>6} {tree_ms:>6}  {oordeel}",
            truncate(&window.app_key(), 18)
        );
    }
    Ok(())
}

/// Maakt één screenshot, draait OCR en rapporteert wat eruit kwam.
fn proefopname(cfg: &Config) -> Result<String> {
    let mut cap = capture::ScreenCapturer::new(&cfg.capture.monitor)?;
    let shots = cap.capture()?;
    let shot = shots
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("geen frame"))?;
    let (w, h) = shot.image.dimensions();

    let engine = ocr::windows_ocr::WindowsOcr::new(cfg.ocr.language.as_deref())
        .context("OCR-engine starten")?;
    let started = std::time::Instant::now();
    let raw = engine.recognize(&shot.image)?;
    let ms = started.elapsed().as_millis();

    let lines = filter::text::normalize(&raw.lines);
    let text = lines.join("\n");
    let score = filter::text::quality(&text);
    let chars = text.chars().count();

    let oordeel = if chars >= cfg.ocr.min_text_len && score >= cfg.ocr.min_quality {
        "wordt als tekst opgeslagen"
    } else {
        "zou terugvallen op beeld"
    };

    Ok(format!(
        "{w}x{h}, {} regels, {chars} tekens, kwaliteit {score:.2} in {ms} ms — {oordeel}",
        lines.len()
    ))
}

fn cmd_config(cfg: Config, path: &std::path::Path, init: bool) -> Result<()> {
    if init {
        if path.exists() {
            return Err(anyhow!(
                "{} bestaat al; verwijder of hernoem het eerst",
                path.display()
            ));
        }
        cfg.save(path)?;
        println!("Configuratie geschreven naar {}", path.display());
        return Ok(());
    }

    println!("# {}", path.display());
    if !path.exists() {
        println!(
            "# (bestaat nog niet — dit zijn de defaults; `capture config --init` schrijft ze weg)"
        );
    }
    println!("{}", toml::to_string_pretty(&cfg)?);
    Ok(())
}

fn cmd_exclude(cfg: Config, action: ExcludeCommand) -> Result<()> {
    let (db, _) = open_store(&cfg)?;
    match action {
        ExcludeCommand::List => {
            let rows = db.list_excluded()?;
            if rows.is_empty() {
                println!("Niets uitgesloten.");
            }
            for (kind, key, reason, first_seen) in rows {
                let reden = if reason == "password_field" {
                    "wachtwoordveld (automatisch)"
                } else {
                    "handmatig"
                };
                println!("{kind:<7} {}  {key}  — {reden}", fmt_ts(first_seen));
            }
        }
        ExcludeCommand::Add { kind, key } => {
            let new = db.mark_excluded(&kind, &key, "manual", Local::now().timestamp())?;
            println!(
                "{}",
                if new {
                    "Uitgesloten."
                } else {
                    "Stond al op de lijst."
                }
            );
        }
        ExcludeCommand::Remove { kind, key } => {
            let removed = db.unexclude(&kind, &key)?;
            println!(
                "{}",
                if removed {
                    "Uitsluiting opgeheven."
                } else {
                    "Stond niet op de lijst."
                }
            );
        }
    }
    Ok(())
}

fn cmd_autostart(action: AutostartCommand) -> Result<()> {
    match action {
        AutostartCommand::Enable => {
            autostart::enable()?;
            println!(
                "Capture start voortaan automatisch op bij het inloggen (met systemtray-icoon)."
            );
        }
        AutostartCommand::Disable => {
            autostart::disable()?;
            println!("Automatisch opstarten uitgeschakeld.");
        }
        AutostartCommand::Status => {
            let status = if autostart::is_enabled() {
                "aan"
            } else {
                "uit"
            };
            println!("Automatisch opstarten staat {status}.");
        }
    }
    Ok(())
}

async fn cmd_search_semantic(
    cfg: Config,
    query: String,
    app: Option<String>,
    since: &str,
    limit: i64,
    json: bool,
) -> Result<()> {
    if query.trim().is_empty() {
        if json {
            print_json(&serde_json::json!({
                "query": query,
                "since": since,
                "count": 0,
                "results": [],
            }))?;
        } else {
            println!("Geef een zoekterm op voor semantisch zoeken.");
        }
        return Ok(());
    }
    if !cfg.embeddings.enabled {
        if json {
            print_json(&serde_json::json!({
                "query": query,
                "since": since,
                "count": 0,
                "results": [],
                "error": "semantisch zoeken is uitgeschakeld",
            }))?;
        } else {
            println!("Semantisch zoeken is uitgeschakeld (embeddings.enabled = false).");
            println!(
                "Zet het aan in {} of via --config.",
                Config::default_path()?.display()
            );
        }
        return Ok(());
    }
    let store = embeddings::make_store(&cfg);
    let provider = embeddings::make_provider(&cfg).await;

    // Check beschikbaarheid
    if let Err(e) = store.ensure_schema().await {
        if json {
            print_json(&serde_json::json!({
                "query": query,
                "since": since,
                "count": 0,
                "results": [],
                "error": e.to_string(),
            }))?;
        } else {
            println!("Vector store niet beschikbaar: {e}");
            println!("Controleer postgres_url en of pgvector geïnstalleerd is.");
        }
        return Ok(());
    }

    let from = Local::now().timestamp() - parse_duration(since)?;
    // Embed query — via embed_query, niet embed: asymmetrische modellen als
    // E5 leren een apart voorvoegsel voor zoekvragen versus opgeslagen tekst.
    let q_emb = tokio::task::spawn_blocking({
        let provider = provider.clone();
        let q = query.clone();
        move || provider.embed_query(&q)
    })
    .await
    .map_err(|e| anyhow!("embed task panicked: {e}"))??;

    let hits = store.search(q_emb, limit.max(1) as usize).await?;
    let hits: Vec<_> = hits
        .iter()
        .filter(|h| app.as_deref().is_none_or(|a| h.document.application == a))
        .filter(|h| h.document.start_time >= from)
        .take(limit.max(1) as usize)
        .collect();

    if json {
        let results = hits
            .iter()
            .map(|hit| {
                let mut value = serde_json::to_value(hit)?;
                if let Some(first_id) = hit.document.source_capture_ids.first() {
                    value
                        .as_object_mut()
                        .expect("SemanticHit serialiseert als object")
                        .insert(
                            "capture_url".into(),
                            serde_json::Value::String(format!(
                                "http://{}:{}/#{}",
                                cfg.server.bind, cfg.server.port, first_id
                            )),
                        );
                }
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        print_json(&serde_json::json!({
            "query": query,
            "since": since,
            "count": results.len(),
            "results": results,
        }))?;
        return Ok(());
    }

    if hits.is_empty() {
        println!("Niets gevonden (semantisch).");
        return Ok(());
    }
    let color = std::io::stdout().is_terminal();
    for hit in hits {
        let when = Local
            .timestamp_opt(hit.document.start_time, 0)
            .single()
            .map(|t| t.format("%d-%m %H:%M").to_string())
            .unwrap_or_default();
        println!(
            "\n{when}  {}  [semantic {:.2}]  {} ({} captures)",
            hit.document.application,
            hit.score,
            truncate(&hit.document.title, 60),
            hit.document.source_capture_ids.len()
        );
        let snippet = hit.snippet.replace('\n', "\n  ");
        println!("  {}", markeer(&snippet, color));
        if let Some(first) = hit.document.source_capture_ids.first() {
            println!(
                "  → http://{}:{}/#{}",
                cfg.server.bind, cfg.server.port, first
            );
        }
        println!(
            "  provenance: {}",
            hit.document
                .source_capture_ids
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
    }
    Ok(())
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

async fn cmd_embeddings_status(cfg: Config) -> Result<()> {
    println!("Embeddings enabled: {}", cfg.embeddings.enabled);
    println!("Provider (config): {}", cfg.embeddings.provider);
    println!(
        "Postgres: {}",
        cfg.embeddings_postgres_url()
            .unwrap_or_else(|| "(geen)".into())
    );
    if !cfg.embeddings.enabled {
        println!("(uitgeschakeld — geen indexering)");
        return Ok(());
    }

    // Bouw de provider écht op — dit is de enige manier om te weten of een
    // fastembed-model daadwerkelijk laadt (of downloadt, eerste keer) in
    // plaats van alleen te herhalen wat er in de config staat. Mislukt het
    // laden, dan valt `make_provider` terug op de mock en staat de reden al
    // in de logs (WARN, dus zichtbaar zonder -v).
    let provider = embeddings::make_provider(&cfg).await;
    println!("Model (geladen): {}", provider.model_name());
    println!("Dimensions (geladen): {}", provider.dimensions());

    let store = embeddings::make_store(&cfg);
    match store.ensure_schema().await {
        Ok(_) => println!("Vector store: beschikbaar"),
        Err(e) => {
            println!("Vector store: niet beschikbaar — {e}");
            return Ok(());
        }
    }
    let n = store.count().await.unwrap_or(0);
    println!("Documenten: {n}");
    // SQLite kant
    let (db, _) = open_store(&cfg)?;
    let total = db.stats(0, chrono::Utc::now().timestamp())?.captures;
    println!("SQLite captures totaal: {total}");
    Ok(())
}

async fn cmd_embeddings_rebuild(cfg: Config, since: &str, limit: i64) -> Result<()> {
    if !cfg.embeddings.enabled {
        return Err(anyhow!("embeddings.enabled is false — zet aan in config"));
    }
    let (db, _) = open_store(&cfg)?;
    let store = embeddings::make_store(&cfg);
    let provider = embeddings::make_provider(&cfg).await;
    store.ensure_schema().await?;

    let from = chrono::Utc::now().timestamp() - parse_duration(since)?;
    // Lees captures sinds `from` — we gebruiken fetch met filter op ts, niet alleen id.
    // Voor eenvoud: lees alle en filter op ts.
    let all = tokio::task::spawn_blocking({
        let db = Arc::clone(&db);
        move || db.fetch_captures_since(0)
    })
    .await
    .map_err(|e| anyhow!("fetch panicked: {e}"))??;

    let filtered: Vec<_> = all
        .into_iter()
        .filter(|c| c.ts >= from)
        .take(if limit > 0 {
            limit as usize
        } else {
            usize::MAX
        })
        .collect();

    println!(
        "Gevonden {} captures sinds {}, bouw documenten...",
        filtered.len(),
        since
    );

    let docs = embeddings::build_documents(
        &filtered,
        cfg.embeddings.window_secs,
        cfg.embeddings.max_content_chars,
        cfg.embeddings.min_chars,
        provider.model_name(),
        provider.dimensions(),
    );
    println!(
        "Gebouwd {} semantic documents (dedup, window {}s)",
        docs.len(),
        cfg.embeddings.window_secs
    );
    if docs.is_empty() {
        println!("Niets te indexeren.");
        return Ok(());
    }
    let texts: Vec<String> = docs.iter().map(|d| d.content.clone()).collect();
    let embs = tokio::task::spawn_blocking(move || provider.embed(&texts))
        .await
        .map_err(|e| anyhow!("embed panicked: {e}"))??;
    let n = store.upsert(docs, embs).await?;
    println!("{n} documenten geïndexeerd.");
    Ok(())
}

async fn cmd_embeddings_purge(cfg: Config, older_than: Option<String>, yes: bool) -> Result<()> {
    let cutoff = if let Some(spec) = older_than {
        chrono::Utc::now().timestamp() - parse_duration(&spec)?
    } else if cfg.storage.retention_days > 0 {
        chrono::Utc::now().timestamp() - cfg.storage.retention_days as i64 * 86_400
    } else {
        println!("Geen retentie ingesteld; geef --older-than op.");
        return Ok(());
    };

    let store = embeddings::make_store(&cfg);
    if !yes {
        let n = store.count().await.unwrap_or(0);
        println!(
            "Zou documenten verwijderen vóór {} (nu {n} docs). Voeg --yes toe.",
            fmt_ts(cutoff)
        );
        return Ok(());
    }
    let n = store.delete_before(cutoff).await?;
    println!(
        "{n} semantische documenten verwijderd vóór {}.",
        fmt_ts(cutoff)
    );
    Ok(())
}

// --- kleine hulpjes -------------------------------------------------------

/// Parseert `30d`, `12h`, `45m`, `90s` of een kaal getal (dagen) naar seconden.
fn parse_duration(spec: &str) -> Result<i64> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(anyhow!("lege tijdsduur"));
    }
    let (digits, unit) = spec.split_at(
        spec.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(spec.len()),
    );
    let n: i64 = digits
        .parse()
        .with_context(|| format!("kan tijdsduur niet lezen: {spec}"))?;

    let secs = match unit.trim() {
        "" | "d" => n
            .checked_mul(86_400)
            .ok_or_else(|| anyhow!("tijdsduur te groot: {spec}"))?,
        "h" => n
            .checked_mul(3_600)
            .ok_or_else(|| anyhow!("tijdsduur te groot: {spec}"))?,
        "m" => n
            .checked_mul(60)
            .ok_or_else(|| anyhow!("tijdsduur te groot: {spec}"))?,
        "s" => n,
        "w" => n
            .checked_mul(604_800)
            .ok_or_else(|| anyhow!("tijdsduur te groot: {spec}"))?,
        other => {
            return Err(anyhow!(
                "onbekende eenheid {other:?}; gebruik s, m, h, d of w"
            ));
        }
    };
    Ok(secs)
}

fn fmt_ts(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|t| t.format("%d-%m-%Y %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn truncate(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// Zet de `<<`/`>>`-markering van FTS5 om naar iets leesbaars.
fn markeer(s: &str, color: bool) -> String {
    if color {
        s.replace("<<", "\x1b[1;33m").replace(">>", "\x1b[0m")
    } else {
        s.replace("<<", "«").replace(">>", "»")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tijdsduur_parsen() {
        assert_eq!(parse_duration("30d").unwrap(), 30 * 86_400);
        assert_eq!(parse_duration("12h").unwrap(), 12 * 3_600);
        assert_eq!(parse_duration("45m").unwrap(), 45 * 60);
        assert_eq!(parse_duration("90s").unwrap(), 90);
        assert_eq!(parse_duration("2w").unwrap(), 2 * 604_800);
        // Een kaal getal betekent dagen.
        assert_eq!(parse_duration("7").unwrap(), 7 * 86_400);
    }

    #[test]
    fn ongeldige_tijdsduur_geeft_een_fout() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("morgen").is_err());
        assert!(parse_duration("5j").is_err());
    }

    #[test]
    fn afkappen_telt_in_tekens_niet_bytes() {
        assert_eq!(truncate("hallo", 10), "hallo");
        assert_eq!(truncate("café-avond", 4), "café…");
    }

    #[test]
    fn search_en_stats_accepteren_json_vlag() {
        let cli = Cli::try_parse_from([
            "capture",
            "search",
            "--json",
            "--full",
            "--semantic",
            "voorbeelden",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Search {
                json: true,
                full: true,
                semantic: true,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["capture", "stats", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Stats { json: true, .. })
        ));
    }

    #[test]
    fn zonder_subcommando_blijft_het_commando_leeg() {
        // `run` vult dat in als `start`; hier alleen dat clap niet met een
        // usage-fout stopt, want dat maakte van een dubbelklik een crash.
        let cli = Cli::try_parse_from(["capture"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn tray_en_verborgen_console_zijn_standaard_aan() {
        // Kale `start`: allebei aan.
        assert_eq!(
            resolve_start_flags(false, false, false, false),
            (true, true)
        );
        // Legacy-vlaggen veranderen daar niets aan.
        assert_eq!(resolve_start_flags(true, false, true, false), (true, true));
        // Expliciet uitzetten wint.
        assert_eq!(
            resolve_start_flags(false, true, false, true),
            (false, false)
        );
    }
}
