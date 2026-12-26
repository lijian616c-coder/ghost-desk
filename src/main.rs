use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use ghost_desk::config::{Config, PortalConfig, PortalView};
use ghost_desk::desktop::DesktopSession;
use ghost_desk::layout::DesktopGrid;
use ghost_desk::monitor::HardwareMonitor;
use ghost_desk::watcher::run_watch_daemon;
use ghost_desk::{arrange_once, restore_named_snapshot, save_current_snapshot};

#[derive(Parser)]
#[command(
    name = "ghost-desk",
    version,
    about = "Zero-trace invisible desktop organizer, anti-sort guard, folder dedup, sticky note & HUD"
)]
struct Cli {
    /// Path to ghost-desk.toml configuration file.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Read-only inspection of current desktop metrics, grid, and icon coordinates.
    List,

    /// Generate a default ghost-desk.toml configuration file.
    Init {
        /// Overwrite existing config file if present.
        #[arg(long)]
        force: bool,
    },

    /// Reset & arrange desktop icons into configured invisible zones (and update lock).
    Arrange {
        /// Preview planned coordinates without moving any desktop icons.
        #[arg(long)]
        dry_run: bool,

        /// Force-disable Windows "Auto Arrange Icons" even if disabled in config.
        #[arg(long)]
        disable_auto_arrange: bool,
    },

    /// Save current desktop icon coordinates to a snapshot file and lock them.
    Snapshot {
        /// Snapshot name (defaults to current display resolution & DPI signature).
        name: Option<String>,
    },

    /// Restore desktop icon coordinates from a saved snapshot (defaults to last_backup).
    Restore {
        /// Snapshot name to restore (defaults to "last_backup").
        name: Option<String>,
    },

    /// Sample and print live hardware telemetry (NVML GPU, CPU, RAM, safe CPU temp, ETW FPS).
    Stats {
        /// Number of 1-second samples to print (default 2).
        #[arg(short, long, default_value_t = 2)]
        samples: u32,
    },

    /// Run full daemon (anti-sort lock guard + new-files zone + folder dedup + portals + panel).
    Watch {
        /// Print diagnostic events to stderr.
        #[arg(short, long)]
        verbose: bool,
    },

    /// Manage desktop folder portals (embedded sidebar-free Explorer views pinned to the desktop).
    Portal {
        #[command(subcommand)]
        action: PortalCmd,
    },
}

#[derive(Subcommand)]
enum PortalCmd {
    /// Add a folder portal (the running daemon picks it up automatically).
    Add {
        /// Folder path the portal permanently points to.
        path: String,
        /// Display name shown in the portal header (defaults to the folder name).
        #[arg(short, long)]
        name: Option<String>,
        /// View mode: details / icons / list / tiles / thumbnails.
        #[arg(short, long, default_value = "details")]
        view: String,
    },
    /// Remove a folder portal by name.
    Remove {
        /// Portal name.
        name: String,
    },
    /// List configured folder portals.
    List,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config.unwrap_or_else(Config::default_path);

    match cli.command {
        Commands::List => {
            let session = DesktopSession::open()?;
            let metrics = session.metrics()?;
            let icons = session.list_icons()?;
            let grid = DesktopGrid::from_metrics(&metrics, &icons);

            println!("Display Key  : {}", metrics.display_key);
            println!(
                "Work Area    : ({}, {}) -> ({}, {}) [{}x{}]",
                metrics.work_area.left,
                metrics.work_area.top,
                metrics.work_area.right,
                metrics.work_area.bottom,
                metrics.work_area.width(),
                metrics.work_area.height()
            );
            println!(
                "Icon Grid    : origin=({}, {}) spacing={}x{} capacity={}x{}",
                grid.origin_x, grid.origin_y, grid.cell_w, grid.cell_h, grid.cols, grid.rows
            );
            println!(
                "Shell Flags  : auto_arrange={} snap_to_grid={}",
                metrics.auto_arrange, metrics.snap_to_grid
            );
            println!("Desktop Dirs : {:?}", metrics.desktop_dirs);
            println!("\nIcons ({}):", icons.len());
            println!(
                "{:<10} {:<12} {:<10} {:<10} {}",
                "KIND", "POS(x,y)", "CELL(c,r)", "EXT", "NAME"
            );
            println!("{}", "-".repeat(72));
            for icon in &icons {
                let (c, r) = grid.point_to_cell(icon.pos);
                println!(
                    "{:<10} {:<12} {:<10} {:<10} {}",
                    icon.kind.to_string(),
                    format!("{},{}", icon.pos.x, icon.pos.y),
                    format!("{c},{r}"),
                    icon.extension.as_deref().unwrap_or("-"),
                    icon.display_name
                );
            }
        }
        Commands::Init { force } => {
            Config::write_default(&config_path, force)?;
            println!("Created default config: {}", config_path.display());
        }
        Commands::Arrange {
            dry_run,
            disable_auto_arrange,
        } => {
            let res = arrange_once(&config_path, dry_run, disable_auto_arrange)?;
            let changed = res.plan.changed_moves();

            println!(
                "Grid: origin=({}, {}) cell={}x{} size={}x{}",
                res.plan.grid.origin_x,
                res.plan.grid.origin_y,
                res.plan.grid.cell_w,
                res.plan.grid.cell_h,
                res.plan.grid.cols,
                res.plan.grid.rows
            );
            println!(
                "{} {} icon(s) ({} would change position):",
                if dry_run { "[DRY-RUN] Planned" } else { "Planned" },
                res.plan.moves.len(),
                changed.len()
            );
            for m in &res.plan.moves {
                let marker = if (m.from.x - m.to.x).abs() > 2 || (m.from.y - m.to.y).abs() > 2 {
                    "->"
                } else {
                    "=="
                };
                println!(
                    "  [{:<10}] ({:>4},{:>4}) {} ({:>4},{:>4}) cell({:>2},{:>2})  {}",
                    m.zone, m.from.x, m.from.y, marker, m.to.x, m.to.y, m.cell.0, m.cell.1,
                    m.display_name
                );
            }

            if dry_run {
                println!("\nDry-run complete. No desktop icons were moved.");
            } else {
                if let Some(backup) = res.backup_path {
                    println!("\nSafety backup saved: {}", backup.display());
                }
                println!("Moved & locked {} icon(s).", res.moved_count);
            }
        }
        Commands::Snapshot { name } => {
            let (snap, path) = save_current_snapshot(&config_path, name)?;
            println!(
                "Saved & locked snapshot '{}' ({} icons) -> {}",
                snap.name,
                snap.entries.len(),
                path.display()
            );
        }
        Commands::Restore { name } => {
            let (snap_name, moved) = restore_named_snapshot(&config_path, name)?;
            println!("Restored & locked snapshot '{snap_name}' ({moved} icon(s) positioned).");
        }
        Commands::Stats { samples } => {
            let mut mon = HardwareMonitor::new(true);
            for i in 0..samples.max(1) {
                std::thread::sleep(Duration::from_millis(1000));
                let s = mon.sample();
                let fps_str = match s.fps {
                    Some(f) => format!(
                        "{f} FPS ({})",
                        s.fps_process.as_deref().unwrap_or("idle")
                    ),
                    None if s.fps_needs_admin => "N/A (requires Admin/PerfLogUsers for ETW)".into(),
                    None => "N/A".into(),
                };
                let gpu_str = format!(
                    "{} | {}% | {}°C | {:.1}/{:.0} GB VRAM | {:.1}W",
                    s.gpu_name.as_deref().unwrap_or("None"),
                    s.gpu_percent.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    s.gpu_temp_c.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    s.gpu_vram_used_gb.unwrap_or(0.0),
                    s.gpu_vram_total_gb.unwrap_or(0.0),
                    s.gpu_power_w.unwrap_or(0.0)
                );
                let cpu_temp_str = match (s.cpu_temp_c, s.cpu_temp_source) {
                    (Some(t), Some(src)) => format!("{t:.1}°C ({src})"),
                    _ => "-- (start HWiNFO64 Shared Memory or CoreTemp for safe CPU temp)".into(),
                };
                println!(
                    "[Sample {}] FPS: {} | GPU: {} | CPU: {:.1}% Temp: {} | RAM: {:.1}/{:.1} GB",
                    i + 1,
                    fps_str,
                    gpu_str,
                    s.cpu_percent,
                    cpu_temp_str,
                    s.ram_used_gb,
                    s.ram_total_gb
                );
            }
        }
        Commands::Watch { verbose } => {
            run_watch_daemon(config_path, verbose)?;
        }
        Commands::Portal { action } => {
            let mut cfg = Config::load_or_default(&config_path)?;
            match action {
                PortalCmd::Add { path, name, view } => {
                    let p = std::path::Path::new(path.trim().trim_matches('"'));
                    if !p.is_dir() {
                        anyhow::bail!("Folder does not exist: {}", p.display());
                    }
                    let abs = std::fs::canonicalize(p)
                        .map(|c| {
                            let s = c.to_string_lossy().to_string();
                            s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
                        })
                        .unwrap_or_else(|_| p.to_string_lossy().to_string());
                    let name = name.unwrap_or_else(|| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| abs.clone())
                    });
                    let view: PortalView = view.parse().map_err(anyhow::Error::msg)?;
                    if cfg.portals.iter().any(|x| x.name == name) {
                        anyhow::bail!("A portal named '{name}' already exists");
                    }
                    cfg.portals.push(PortalConfig {
                        name: name.clone(),
                        path: abs.clone(),
                        view,
                    });
                    cfg.save(&config_path)?;
                    println!("Added portal '{name}' -> {abs}");
                }
                PortalCmd::Remove { name } => {
                    let before = cfg.portals.len();
                    cfg.portals.retain(|x| x.name != name);
                    if cfg.portals.len() == before {
                        anyhow::bail!("No portal named '{name}'");
                    }
                    cfg.save(&config_path)?;
                    println!("Removed portal '{name}'");
                }
                PortalCmd::List => {
                    if cfg.portals.is_empty() {
                        println!("No folder portals configured.");
                    }
                    for x in &cfg.portals {
                        println!("{:<16} {:<11} {}", x.name, format!("{:?}", x.view), x.path);
                    }
                }
            }
        }
    }

    Ok(())
}
