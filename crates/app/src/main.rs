#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Takeout Restorer - CLI & GUI application entry point.

use app_core::config::Config;
use app_core::events::{AppEvent, Broadcaster, EventPublisher};
use app_core::logger::init_logging;
use clap::Parser;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use shared_ui::{CommandDispatcher, SnapshotPolicy, UiCommand, ViewModelUpdater};

#[cfg(feature = "gui")]
use gui::GuiRunner;

/// Command-line arguments for launching the application in headless or GUI mode.
#[derive(Parser, Debug)]
#[command(author, version, about = "Takeout Restorer - Metadata restorer for Google Photos Takeout", long_about = None)]
struct Cli {
    /// Launch the graphical user interface.
    #[arg(long, help = "Launch the graphical user interface")]
    gui: bool,

    /// One or more input paths (directories or zip files) containing Google Takeout data.
    #[arg(required = false)]
    inputs: Vec<PathBuf>,

    /// The destination directory where restored media will be saved.
    #[arg(short, long, required = false)]
    output: Option<PathBuf>,

    /// Optional path to explicitly set the SQLite state database location.
    #[arg(long)]
    db_path: Option<PathBuf>,

    /// If true, uses the system-installed ExifTool instead of the embedded downloader.
    #[arg(long)]
    use_system_exiftool: bool,
}

use app::CoreDispatcher;

/// Entry point for the application. Initializes logging, parses CLI arguments,
/// and delegates to either the `GuiRunner` or the headless `CoreDispatcher` depending on arguments.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        let is_cli = args.len() > 1 && !args.iter().any(|a| a == "--gui");
        if is_cli {
            unsafe {
                #[link(name = "kernel32")]
                extern "system" {
                    fn AttachConsole(dw_process_id: u32) -> i32;
                }
                AttachConsole(0xFFFF_FFFF);
            }
        }
    }

    init_logging();
    let cli = Cli::parse();

    let publisher = Arc::new(Broadcaster::new());
    let event_rx = publisher.subscribe();

    let snapshot_rx = ViewModelUpdater::spawn(
        event_rx,
        SnapshotPolicy::Debounced(std::time::Duration::from_millis(1000)),
    );

    let config_dir =
        directories::ProjectDirs::from("", "TakeoutRestorerTeam", "GooglePhotosRestorer")
            .map(|dirs| dirs.config_dir().to_path_buf())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let recent_runs = app_core::state_db::get_recent_runs(&config_dir);
    publisher.publish(AppEvent::RecentRunsLoaded(recent_runs));

    let config = Config::load().unwrap_or_default();
    publisher.publish(AppEvent::ConfigChanged(config.clone()));

    let cancel_token = Arc::new(AtomicBool::new(false));
    let pause_token = Arc::new(AtomicBool::new(false));

    let dispatcher = Arc::new(CoreDispatcher {
        cancel_token: Arc::clone(&cancel_token),
        pause_token: Arc::clone(&pause_token),
        publisher: Arc::clone(&publisher),
        input_dirs: Arc::new(Mutex::new(cli.inputs.clone())),
        output_dir: Arc::new(Mutex::new(cli.output.clone())),
        db_path: Arc::new(Mutex::new(cli.db_path.clone())),
        use_system_exiftool: Arc::new(Mutex::new(cli.use_system_exiftool)),
        concurrency_limit: Arc::new(Mutex::new(config.effective_worker_count())),
        config: Arc::new(Mutex::new(config.clone())),
        is_running: Arc::new(AtomicBool::new(false)),
        pipeline_thread: Arc::new(Mutex::new(None)),
    });

    #[cfg(feature = "gui")]
    if cli.gui || (cli.inputs.is_empty() && cli.output.is_none()) {
        let dispatcher_gui = Arc::clone(&dispatcher);
        let runner = GuiRunner::new(dispatcher, snapshot_rx, config.ui.theme.clone());
        let res = runner.run();

        // Request cooperative cancellation and wait for the pipeline thread to flush
        // SQLite WAL and close ExifTool cleanly before forceful fallback cleanup.
        cancel_token.store(true, Ordering::SeqCst);
        dispatcher_gui.join_pipeline();

        app_core::exiftool::cleanup_all_processes();
        app_core::logger::close_active_log_file();

        res?;
        return Ok(());
    }

    if cli.inputs.is_empty() || cli.output.is_none() {
        eprintln!("Error: CLI mode requires input and output arguments. Or use --gui.");
        std::process::exit(1);
    }

    let dispatcher_ctrlc = dispatcher.clone();
    let ctrlc_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ctrlc_count_clone = Arc::clone(&ctrlc_count);
    ctrlc::set_handler(move || {
        let count = ctrlc_count_clone.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            eprintln!("\nCancellation requested. Finishing current operations cleanly... (press Ctrl+C again to force exit)");
            let _ = dispatcher_ctrlc.dispatch(UiCommand::CancelProcessing);
        } else {
            eprintln!("\nForced termination requested. Terminating ExifTool and exiting.");
            app_core::exiftool::cleanup_all_processes();
            std::process::exit(130);
        }
    })
    .map_err(|e| app_core::error::AppError::Io(std::io::Error::other(e.to_string())))?;

    dispatcher.dispatch(UiCommand::StartProcessing)?;

    println!("--- Takeout Restorer ---");
    use std::io::Write;
    let mut last_len: usize = 0;
    while let Some(snapshot) = snapshot_rx.wait_changed() {
        let line = format!(
            "Progress: {} | ETA: {} | Speed: {} | Phase: {} | Errors: {}",
            snapshot.formatted_progress,
            snapshot.eta_text,
            snapshot.speed_text,
            snapshot.current_phase_text,
            snapshot.error_count,
        );

        let pad_len = last_len.saturating_sub(line.len());
        print!("\r{}{}", line, " ".repeat(pad_len));
        let _ = std::io::stdout().flush();
        last_len = line.len();

        if !snapshot.fatal_error_message.is_empty() {
            eprintln!("\nFATAL ERROR: {}", snapshot.fatal_error_message);
        }

        if snapshot.is_finished {
            println!();
            break;
        }
    }

    // Await background pipeline thread completion cleanly
    dispatcher.join_pipeline();

    // Print final summary with error information
    let final_snapshot = snapshot_rx.borrow();
    if final_snapshot.has_errors {
        eprintln!(
            "Restoration completed with {} error(s). {} OK | {} skipped | {} unmatched.",
            final_snapshot.error_count,
            final_snapshot.ok_count,
            final_snapshot.skipped_count,
            final_snapshot.unmatched_count,
        );
        if !final_snapshot.fatal_error_message.is_empty() {
            eprintln!("Fatal: {}", final_snapshot.fatal_error_message);
        }
    } else {
        println!(
            "Restoration completed successfully. {} files processed.",
            final_snapshot.ok_count,
        );
    }

    // Ensure all ExifTool zombie processes are forcefully killed on CLI exit
    app_core::exiftool::cleanup_all_processes();
    app_core::logger::close_active_log_file();
    Ok(())
}
