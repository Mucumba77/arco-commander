use crate::commands::{Dialog, Pending};
use crate::panel::{ArchiveTab, FtpLocation, FtpTab, Location, Panel, ShellLocation, Tab};
use crate::preview;
use crate::shortcuts;
use crate::{Colors, MainWindow, SettingsData, display_path};
use arco_core::archive_view::{self, Catalog};
use arco_core::files::{self, Directory, Kind, Transfer, TransferReport};
use arco_core::profile::{self, ListFont, Profile, TabLock, TcImport};
use arco_core::rename;
use arco_core::tools::{PreviewEncoding, PreviewMode};
use arco_windows::DiskSpace;
use arco_windows::ftp;
use slint::winit_030::{
    EventResult, WinitWindowAccessor, winit::event::WindowEvent, winit::window::Theme,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

mod administration;
mod advanced_search;
pub(crate) use advanced_search::run_search_worker;
mod archive_actions;
mod associations;
mod auxiliary;
mod buttonbars;
mod configuration;
mod directory_tree;
mod favorites;
mod folder_actions;
mod ftp_edit;
mod ftp_links;
mod ftp_panel;
mod ftp_profiles;
pub(crate) use ftp_profiles::{KnownHostProposal, NetworkImport};
mod ftp_sync;
mod ignore;
mod job_progress;
mod network_command_templates;
mod network_crypto;
mod network_schedule;
mod network_watch;
pub(crate) use job_progress::Description as JobDescription;
mod keyboard;
mod pointer;
pub(crate) mod product;
mod settings;
pub(crate) use settings::SettingsPage;
mod linked_navigation;
pub(crate) mod lister;
pub(crate) mod menu;
mod metadata_actions;
mod metadata_edit;
mod navigation;
mod packer_profiles;
mod plugin_files;
mod plugins;
mod print_actions;
pub(crate) mod properties;
mod rename_setup;
mod selection_tools;
mod shell_panel;
mod sync_actions;
mod tabs;
mod terminal;
mod text_compare;
mod thumbnails;
mod transfer_presets;
mod transfer_queue;
pub(crate) use transfer_queue::{Access as TransferAccess, NetworkTransfer};
pub(crate) mod utilities;
mod view_setup;
mod wdx;
mod wfx_panel;
mod wfx_prompts;
mod wlx;
mod workspaces;
pub(crate) use administration::Setup as AdministrationSetup;
pub(crate) use advanced_search::DuplicateSelectionState;
pub(crate) use advanced_search::duplicate_result;
pub(crate) use advanced_search::{Review as AdvancedSearchReview, Setup as AdvancedSearchSetup};
pub(crate) use archive_actions::{ArchiveInput, StagedPreview};
pub(crate) use associations::Setup as AssociationSetup;
pub(crate) use favorites::{Setup as FavoriteSetup, label as favorite_label, tc_profile};
pub(crate) use ftp_edit::{Draft as FtpDraft, DraftEditor, DraftUpload, TextEdit};
pub(crate) use ftp_panel::FtpEdit;
pub(crate) use ftp_panel::SearchHit as FtpSearchHit;
pub(crate) use ftp_panel::{S3DeleteMode, S3History, S3HistoryAction};
pub(crate) use ftp_profiles::{FtpConnectMode, SshProfileLogin};
pub(crate) use ftp_sync::modified as ftp_modified;
pub(crate) use linked_navigation::LinkedFolder;
pub(crate) use lister::ViewerRequest;
pub(crate) use plugin_files::PluginFileAction;
pub(crate) use rename_setup::Setup as RenameSetup;
pub(crate) use sync_actions::{NetworkCopy, SyncReview, SyncSetup};
pub(crate) use transfer_queue::ConflictTicket;
pub(crate) use transfer_queue::TransferTask;
pub(crate) use transfer_queue::journal::Action as JournalAction;
pub(crate) use view_setup::Setup as ViewSetup;
pub(crate) use wdx::SearchTarget as WdxSearchTarget;
pub(crate) use wdx::{EditInput as WdxEditInput, EditTarget as WdxEditTarget};
pub(crate) use wfx_prompts::PromptTicket;
pub(crate) use workspaces::WorkspaceDialog;

const FILE_FONT_SIZES: [u8; 4] = [12, 14, 16, 18];

pub enum Navigation {
    Refresh,
    Jump,
    Focus(PathBuf),
    Up,
    Back,
    Forward,
    Linked,
    FtpProfile {
        local: Option<PathBuf>,
        opposite_request: u64,
        link_navigation: bool,
    },
}

pub enum Outcome {
    Release(product::Release),
    Space(product::UsageMap),
    GitStatus {
        side: usize,
        request: u64,
        path: PathBuf,
        summary: String,
        marks: std::collections::BTreeMap<PathBuf, String>,
    },
    UtilityReady(utilities::Task),
    UtilityReport(utilities::Report),
    Properties(Box<properties::Sheet>),
    MetadataEdited(&'static str, TransferReport),
    Notice(String),
    Text(String, String),
    SearchReview(Box<AdvancedSearchReview>),
    SearchFeed(Box<AdvancedSearchReview>, Option<ArchiveTab>),
    DuplicateSelection(i32, Result<std::collections::HashSet<PathBuf>, String>),
    FileComment(PathBuf, Option<String>),
    PrintPreview(String, String),
    TransferFinished(TransferReport),
    TransferReview(Box<TransferTask>, String),
    ClipboardText(String),
    Entries {
        side: usize,
        location: Location,
        request: u64,
        entries: Directory,
        label: String,
        scope: arco_core::view_settings::Scope,
    },
    Report(String, TransferReport),
    UndoResult(Vec<transfer_queue::journal::Receipt>, TransferReport),
    RenamePreview(rename::Plan),
    RenameNameList(rename_setup::NameList, Option<tempfile::TempDir>),
    Renamed(rename::Plan),
    Sync(Box<SyncReview>),
    ComparedPanels {
        roots: [PathBuf; 2],
        requests: [u64; 2],
        marks: arco_core::sync::PanelMarks,
        hide_equal: bool,
    },
    FolderSizes {
        side: usize,
        request: u64,
        root: PathBuf,
        sizes: std::collections::BTreeMap<PathBuf, u64>,
        skipped: usize,
    },
    Ftp(FtpView),
    #[cfg(windows)]
    FtpProxyDetected {
        selection: i32,
        address: String,
        security: i32,
        result: Result<ftp::HttpProxy, String>,
    },
    FtpRecycleBin(usize, u64, crate::panel::FtpLocation),
    LinkedFolder(Box<LinkedFolder>),
    FtpSearch {
        side: usize,
        request: u64,
        location: FtpLocation,
        hits: Vec<ftp_panel::SearchHit>,
    },
    FtpMounted {
        side: usize,
        request: u64,
        location: Location,
        navigation: Navigation,
        directory: Box<LoadedDirectory>,
    },
    PluginsUpdated(usize, Option<String>),
    FtpEditReady(Box<FtpDraft>, DraftEditor),
    FtpEditFinished(Box<FtpDraft>, DraftUpload, Option<String>),
    FtpEditStopped(PathBuf, String, files::TransferReport),
    RemoteLinkLoaded(FtpEndpoint, String, String),
    RemoteLinkResolved {
        side: usize,
        request: u64,
        location: FtpLocation,
        target: Box<ftp::ResolvedLink>,
        preview: Option<bool>,
    },
    S3Tags(Box<(FtpLocation, ftp::Entry, ftp::S3Tags)>),
    S3History(Box<S3History>),
    S3Versioning(FtpEndpoint, String, ftp::S3VersioningConfig),
    Imported(TcImport),
    ImportedTabs(String, Box<arco_core::profile::TcTabs>),
    TabFile(Box<arco_core::profile::TcTabs>, bool),
    ImportedFtp(Vec<(String, arco_core::profile::TcFtpSite)>),
    ImportedNetwork(Vec<arco_core::winscp::ImportedSite>),
    ImportedWorkspaces(Vec<arco_core::winscp::ImportedWorkspace>),
    ImportedKnownHosts(Vec<KnownHostProposal>),
    ScheduledNetworkTasks(Vec<arco_windows::task_schedule::Task>),
    PluginPreview(String, arco_core::plugin::HostProcess),
    PluginPackage(Box<arco_core::plugin::Package>),
    PluginImport(arco_core::plugin::TcRegistrations),
    WdxFields(
        Box<arco_core::plugin::Registration>,
        Vec<arco_core::plugin::Row>,
        Option<WdxSearchTarget>,
    ),
    WfxColumnFields(
        Box<arco_core::plugin::Registration>,
        Option<String>,
        Vec<arco_core::plugin::WfxField>,
    ),
    WdxSorted(Vec<files::Entry>),
    WdxEditable(wdx::EditTarget, Vec<arco_core::plugin::WdxEditableField>),
    IgnoreImported(String),
    Preview {
        path: PathBuf,
        mode: PreviewMode,
        page: arco_core::tools::Preview,
    },
    ViewerPage(Viewer, arco_core::tools::Preview),
    ViewerNotice(String),
    TextCompared(Arc<arco_core::text_compare::Session>, usize, bool),
    ComparisonSaved(String),
    BinaryCompared(
        Arc<arco_core::tools::BinaryComparison>,
        arco_core::tools::BinaryPage,
        bool,
    ),
    LocalShares(Vec<arco_windows::LocalShare>),
    VolumeLabel(arco_windows::Volume),
    Image(PathBuf, image::RgbaImage),
    RichPreview(PathBuf, preview::Rich),
    StagedPreview(StagedPreview, preview::Content),
}

enum Event {
    UpdateAvailable(product::Release),
    RecoveryAvailable,
    Load {
        side: usize,
        id: u64,
        target: Location,
        navigation: Navigation,
        directory: io::Result<Box<LoadedDirectory>>,
    },
    Progress {
        detail: String,
        fraction: f32,
        sample: Option<job_progress::Sample>,
    },
    ProgressFeed(std::sync::Arc<std::sync::Mutex<Option<job_progress::Sample>>>),
    PluginPrompt(PromptTicket),
    SshChallenge(ftp::SshChallenge),
    #[cfg(windows)]
    SshTerminalError(String),
    TransferConflict(ConflictTicket),
    WdxValues(wdx::Values),
    WfxDefaultView(PathBuf, Option<arco_core::view_settings::CustomView>),
    ViewIcon(String, Option<image::RgbaImage>),
    Thumbnails(thumbnails::Loaded),
    TreeLoaded(directory_tree::Loaded),
    QuickPreview(QuickTarget, wlx::QuickResult),
    SeparateSearch(u64, Box<advanced_search::WindowAction>),
    NetworkPublished(usize, usize),
    NetworkWatchEnded(Result<(), String>),
    Finished {
        outcome: Result<Outcome, String>,
        refresh: bool,
    },
}

struct DirectoryRequest {
    id: u64,
    target: Location,
    navigation: Navigation,
    cached: Option<Arc<Catalog>>,
    password: Option<crate::panel::ArchivePassword>,
    comments: bool,
    hidden: bool,
}

pub(crate) struct LoadedDirectory {
    directory: Directory,
    space: Option<DiskSpace>,
    archive: Option<ArchiveTab>,
    ftp: Option<FtpTab>,
    shell: std::collections::BTreeMap<PathBuf, arco_windows::ShellFolder>,
}

fn load_directory(
    target: &mut Location,
    cached: Option<Arc<Catalog>>,
    password: Option<crate::panel::ArchivePassword>,
    comments: bool,
    hidden: bool,
    reload_remote: bool,
    job: &JobContext,
) -> io::Result<LoadedDirectory> {
    let cancel = &job.cancel;
    match target {
        Location::Local(path) => {
            *path = std::path::absolute(&*path)?;
            let mut directory = files::list_cancellable(path, cancel)?;
            if comments {
                match arco_core::descriptions::read(path) {
                    Ok(comments) => {
                        for entry in &mut directory.entries {
                            entry.comment = comments
                                .get(&arco_core::descriptions::key(&entry.name))
                                .map(|text| Arc::from(text.as_str()));
                        }
                    }
                    Err(error) => directory.errors.push(error.to_string()),
                }
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let space = arco_windows::disk_space(path);
            Ok(LoadedDirectory {
                directory,
                space,
                archive: None,
                ftp: None,
                shell: Default::default(),
            })
        }
        Location::Archive { file, folder } => {
            *file = std::path::absolute(&*file)?;
            let catalog = match cached {
                Some(catalog) if catalog.unchanged(file) => catalog,
                _ => Arc::new(Catalog::read_with_password(
                    file,
                    password.as_ref().map(|password| password.as_str()),
                    cancel,
                )?),
            };
            let entries = catalog.rows(folder)?;
            Ok(LoadedDirectory {
                directory: Directory {
                    entries,
                    errors: Vec::new(),
                },
                space: None,
                archive: Some(ArchiveTab {
                    file: file.clone(),
                    folder: folder.clone(),
                    catalog,
                    password,
                }),
                ftp: None,
                shell: Default::default(),
            })
        }
        Location::Ftp(location) => ftp_panel::read_panel(location, reload_remote, cancel),
        Location::Wfx(location) => wfx_panel::read_panel(location, job),
        Location::Shell(location) => shell_panel::read_panel(location, hidden, cancel),
    }
}

#[derive(Clone, Eq, PartialEq)]
struct QuickTarget {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: Option<u64>,
    archive: Option<(PathBuf, u64, bool)>,
}

#[derive(Clone)]
pub struct JobContext {
    pub archives: arco_core::archive_settings::Settings,
    pub cancel: Arc<AtomicBool>,
    sender: Sender<Event>,
}

impl JobContext {
    fn progress_feed(&self) -> std::sync::Arc<std::sync::Mutex<Option<job_progress::Sample>>> {
        let feed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let _ = self.sender.send(Event::ProgressFeed(feed.clone()));
        feed
    }
    pub fn progress(&self, value: String) {
        self.progress_fraction(value, -1.0);
    }

    pub fn phase(&self, phase: &str) {
        self.measured_progress(
            String::new(),
            job_progress::Sample {
                phase: phase.into(),
                ..Default::default()
            },
        );
    }

    fn progress_fraction(&self, detail: String, fraction: f32) {
        let _ = self.sender.send(Event::Progress {
            detail,
            fraction,
            sample: None,
        });
    }

    fn measured_progress(&self, detail: String, sample: job_progress::Sample) {
        let fraction = sample
            .total
            .map(|n| n.saturating_add(sample.logical))
            .filter(|&total| total > 0)
            .map_or(-1.0, |total| {
                (sample.completed.saturating_add(sample.logical).min(total) as f64 / total as f64)
                    as f32
            });
        let _ = self.sender.send(Event::Progress {
            detail,
            fraction,
            sample: Some(sample),
        });
    }

    pub fn step_progress(&self, source: String, index: usize, total: usize) {
        let _ = self.sender.send(Event::Progress {
            detail: String::new(),
            fraction: if total == 0 {
                -1.0
            } else {
                index.saturating_sub(1).min(total) as f32 / total as f32
            },
            sample: Some(job_progress::Sample {
                source,
                items: Some((index, Some(total))),
                ..Default::default()
            }),
        });
    }

    pub fn deletion_progress(&self, source: String, processed: usize, total: usize) {
        self.entry_progress(source, processed, total, "");
    }

    pub fn entry_progress(&self, source: String, processed: usize, total: usize, phase: &str) {
        self.entry_progress_to(source, String::new(), processed, total, phase);
    }

    fn entry_progress_to(
        &self,
        source: String,
        target: String,
        processed: usize,
        total: usize,
        phase: &str,
    ) {
        let _ = self.sender.send(Event::Progress {
            detail: String::new(),
            fraction: if total == 0 {
                -1.0
            } else {
                processed.min(total) as f32 / total as f32
            },
            sample: Some(job_progress::Sample {
                phase: phase.into(),
                source,
                target,
                items: Some((processed.saturating_add(1).min(total), Some(total))),
                processed_items: Some(processed.min(total)),
                ..Default::default()
            }),
        });
    }

    pub fn rename_progress(&self, update: rename::Progress<'_>) {
        let phase = match update.phase {
            rename::Phase::Staging => "Umbenennung vorbereiten …",
            rename::Phase::Publishing => "Neue Namen übernehmen …",
            rename::Phase::Recovering => "Vorherige Namen wiederherstellen …",
        };
        if update.phase == rename::Phase::Recovering {
            self.measured_progress(
                String::new(),
                job_progress::Sample {
                    phase: phase.into(),
                    source: display_path(update.source),
                    target: display_path(update.target),
                    recovering: true,
                    ..Default::default()
                },
            );
        } else {
            self.entry_progress_to(
                display_path(update.source),
                display_path(update.target),
                update.completed,
                update.total,
                phase,
            );
        }
    }

    pub fn ftp_download_progress(
        &self,
        source: String,
        expected: Option<u64>,
    ) -> impl FnMut(ftp::DownloadProgress) + '_ {
        self.ftp_progress(
            source,
            expected,
            "Datei herunterladen …",
            "Download prüfen …",
        )
    }

    pub fn ftp_progress(
        &self,
        source: String,
        expected: Option<u64>,
        receiving: &'static str,
        verifying: &'static str,
    ) -> impl FnMut(ftp::DownloadProgress) + '_ {
        let mut last = Instant::now() - Duration::from_secs(1);
        move |p| {
            if p.phase != ftp::DownloadPhase::Receiving {
                let phase = match p.phase {
                    ftp::DownloadPhase::Reconnecting => "Verbindung erneut herstellen …",
                    _ => verifying,
                };
                last = Instant::now() - Duration::from_secs(1);
                self.measured_progress(
                    String::new(),
                    job_progress::Sample {
                        source: source.clone(),
                        phase: phase.into(),
                        ..Default::default()
                    },
                );
            } else if last.elapsed() >= Duration::from_millis(100) || p.total == Some(p.received) {
                last = Instant::now();
                self.measured_progress(
                    String::new(),
                    job_progress::Sample {
                        phase: receiving.into(),
                        source: source.clone(),
                        completed: p.received,
                        total: p.total.or(expected).filter(|&total| total >= p.received),
                        ..Default::default()
                    },
                );
            }
        }
    }

    pub fn archive_progress(&self) -> impl FnMut(files::Progress<'_>) + '_ {
        self.archive_progress_phase("")
    }

    pub fn archive_progress_phase(&self, phase: &str) -> impl FnMut(files::Progress<'_>) + '_ {
        let phase = phase.to_owned();
        let interval = std::time::Duration::from_millis(100);
        let mut last = std::time::Instant::now() - interval;
        move |progress| {
            if progress.phase == files::ProgressPhase::Finalizing {
                self.phase("Archiv wird abgeschlossen …");
                return;
            }
            if last.elapsed() >= interval || progress.copied == progress.total {
                last = std::time::Instant::now();
                self.measured_progress(
                    String::new(),
                    job_progress::Sample {
                        phase: phase.clone(),
                        completed: progress.copied,
                        total: Some(progress.total),
                        source: display_path(progress.path),
                        items: progress.items.map(|(index, total)| (index, Some(total))),
                        file_fraction: progress.current.filter(|&(_, total)| total > 0).map(
                            |(copied, total)| (copied.min(total) as f64 / total as f64) as f32,
                        ),
                        ..Default::default()
                    },
                );
            }
        }
    }
}

#[derive(Clone)]
pub struct Viewer {
    pub path: PathBuf,
    pub mode: PreviewMode,
    pub offset: u64,
    pub next: u64,
    pub previous: Vec<u64>,
    pub length: u64,
    pub encoding: PreviewEncoding,
    pub last_hit: Option<(String, u64)>,
}

pub struct FtpView {
    pub session: Arc<ftp::Session>,
    pub directory: ftp::Url,
    pub listing: ftp::Listing,
}

pub use arco_app::network_sync::FtpEndpoint;

pub struct App {
    pub window: slint::Weak<MainWindow>,
    pub panels: [Panel; 2],
    closed_tabs: Vec<tabs::ClosedTab>,
    pub active: usize,
    pub profile: Profile,
    system_light: Option<bool>,
    file_colors: Rc<Vec<arco_core::view_settings::CompiledColor>>,
    ignore: Option<Arc<arco_core::ignore::IgnoreList>>,
    profile_path: PathBuf,
    save_profile: bool,
    pub pending: Option<Pending>,
    notices: RefCell<auxiliary::Notices>,
    deferred_results: std::collections::VecDeque<Outcome>,
    plugin_prompts: std::collections::VecDeque<PromptTicket>,
    ssh_challenges: std::collections::VecDeque<ftp::SshChallenge>,
    wdx_pending: Option<wdx::Running>,
    wdx_sort_request: Option<wdx::SortRequest>,
    wdx_next_side: usize,
    wfx_default_views: view_setup::WfxDefaultViews,
    view_lifecycle: view_setup::ViewRuntime,
    thumbnail_jobs: [Option<thumbnails::Running>; 2],
    trees: [Option<directory_tree::Tree>; 2],
    tree_loading: [bool; 2],
    pub undo: Option<rename::Plan>,
    pub(crate) plugin_filter: String,
    pub(crate) rename_draft: Option<crate::commands::RenameDraft>,
    pub viewer: Option<Viewer>,
    pub staged_preview: Option<StagedPreview>,
    terminals: Vec<crate::TerminalWindow>,
    listers: Vec<lister::Deck>,
    buttonbar_edit_path: Vec<usize>,
    pub(crate) navigation_rows: Vec<crate::NavigationRow>,
    pub(crate) configuration_draft: Option<configuration::Draft>,
    buttonbar_switches: [Vec<Vec<arco_core::profile::ButtonbarButton>>; 2],
    separate_search: Option<advanced_search::SeparateSearch>,
    search_history: advanced_search::History,
    pub(crate) preview_image_path: Option<PathBuf>,
    quick_open: bool,
    quick_requested: Option<QuickTarget>,
    quick_running: bool,
    quick_ready: bool,
    quick_cancel: Option<Arc<AtomicBool>>,
    quick_embedded: Option<Box<wlx::EmbeddedPreview>>,
    quick_web: Rc<RefCell<wlx::QuickWeb>>,
    quick_skip_plugin: bool,
    plugin_previews: Vec<(String, arco_core::plugin::HostProcess)>,
    pub ftp: Option<FtpView>,
    ftp_folder_filter: Option<String>,
    pub fxp_source: Option<FtpEndpoint>,
    ftp_drafts: Vec<FtpDraft>,
    ftp_edit_monitor: ftp_edit::Monitor,
    network_watch: Option<network_watch::Running>,
    linked_navigation: Option<linked_navigation::Pair>,
    pending_navigation_link: Option<[u64; 2]>,
    sender: Sender<Event>,
    receiver: Receiver<Event>,
    pub job: Option<Arc<AtomicBool>>,
    job_progress: job_progress::Tracker,
    progress_feed: Option<std::sync::Arc<std::sync::Mutex<Option<job_progress::Sample>>>>,
    transfers: transfer_queue::Queue,
    next_request: u64,
    loader_cancel: [Option<Arc<AtomicBool>>; 2],
    waiting_loads: [Option<DirectoryRequest>; 2],
    drops: Option<(usize, arco_windows::FileDropAction, Vec<PathBuf>)>,
    pointer_clicks: pointer::Clicks<(usize, Location, usize, Option<PathBuf>)>,
    ftp_clicks: pointer::Clicks<(ftp::Url, i32)>,
    context_menu_open: bool,
    bindings: shortcuts::Bindings,
    shortcut_editor: Option<keyboard::Editor>,
    #[cfg(windows)]
    shortcut_hook: Option<arco_windows::ShortcutHook>,
    timer: Timer,
    drive_timer: Timer,
    view_drive_revision: u64,
}

pub fn run(
    window: &MainWindow,
    profile: Profile,
    fallback: PathBuf,
    profile_path: PathBuf,
    profile_error: Option<String>,
) -> Rc<RefCell<App>> {
    let (sender, receiver) = mpsc::channel();
    let panels = profile
        .panels
        .clone()
        .map(|panel| Panel::from_saved(panel, &fallback));
    let active = profile.active_panel.min(1);
    let bindings = shortcuts::effective(&profile.shortcuts);
    let file_colors = Rc::new(profile.views.compile_colors());
    let ignored = profile
        .ignore_enabled
        .then(|| arco_core::ignore::IgnoreList::parse(&profile.ignore_rules))
        .transpose();
    let (ignore, ignore_error) = match ignored {
        Ok(ignore) => (ignore.map(Arc::new), None),
        Err(error) => (None, Some(error)),
    };
    let app = Rc::new(RefCell::new(App {
        window: window.as_weak(),
        panels,
        closed_tabs: Vec::new(),
        active,
        profile,
        system_light: None,
        file_colors,
        ignore,
        profile_path,
        save_profile: profile_error.is_none(),
        pending: None,
        notices: Default::default(),
        deferred_results: Default::default(),
        plugin_prompts: Default::default(),
        ssh_challenges: Default::default(),
        wdx_pending: None,
        wdx_sort_request: None,
        wdx_next_side: 0,
        wfx_default_views: view_setup::WfxDefaultViews::default(),
        view_lifecycle: view_setup::ViewRuntime::default(),
        thumbnail_jobs: [None, None],
        trees: [None, None],
        tree_loading: [false; 2],
        undo: None,
        plugin_filter: String::new(),
        rename_draft: None,
        viewer: None,
        staged_preview: None,
        terminals: Vec::new(),
        listers: Vec::new(),
        buttonbar_edit_path: Vec::new(),
        navigation_rows: Vec::new(),
        configuration_draft: None,
        buttonbar_switches: Default::default(),
        separate_search: None,
        search_history: Default::default(),
        preview_image_path: None,
        quick_open: false,
        quick_requested: None,
        quick_running: false,
        quick_ready: false,
        quick_cancel: None,
        quick_embedded: None,
        quick_web: Default::default(),
        quick_skip_plugin: false,
        plugin_previews: Vec::new(),
        ftp: None,
        fxp_source: None,
        ftp_drafts: Vec::new(),
        ftp_edit_monitor: Default::default(),
        ftp_folder_filter: None,
        network_watch: None,
        linked_navigation: None,
        pending_navigation_link: None,
        sender,
        receiver,
        job: None,
        job_progress: job_progress::Tracker::default(),
        progress_feed: None,
        transfers: Default::default(),
        next_request: 0,
        loader_cancel: [None, None],
        waiting_loads: [None, None],
        drops: None,
        pointer_clicks: pointer::Clicks::default(),
        ftp_clicks: pointer::Clicks::default(),
        context_menu_open: false,
        bindings,
        shortcut_editor: None,
        #[cfg(windows)]
        shortcut_hook: None,
        timer: Timer::default(),
        drive_timer: Timer::default(),
        view_drive_revision: 0,
    }));
    let weak = Rc::downgrade(&app);
    window.on_action(move |name| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().action(name.as_str());
        }
    });
    menu::connect(window, &app);
    let weak = Rc::downgrade(&app);
    window.on_command_line(move |line| {
        weak.upgrade()
            .is_some_and(|app| app.borrow_mut().command_line(line.as_str()))
    });
    let weak = Rc::downgrade(&app);
    window.on_panel_action(move |side, name| {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            app.set_active(side as usize);
            app.action(name.as_str());
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_navigate(move |side, path| {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            app.set_active(side as usize);
            app.navigate_text(path.as_str());
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_select_crumb(move |side, index| {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            let side = side as usize;
            if app.panels[side].current().deferred.is_some() {
                app.set_active(side);
                app.open_deferred_tab();
                return;
            }
            let path = app.panels[side]
                .current()
                .crumbs()
                .into_iter()
                .nth(index as usize);
            if let Some(path) = path {
                app.set_active(side);
                app.load_location(side, path, Navigation::Jump);
            }
        }
    });
    let weak = Rc::downgrade(&app);
    lister::bind_reader(window.global::<Colors>());
    window.on_settings_match(|query,index,label|{
        let keywords=[
            "Design Sprache Helligkeit Farben Akzent Darstellung Zeilenabstand Dichte hell dunkel Windows Update GitHub Aktualisierungen",
            "Symbolleiste Toolbar Menü Fenster Pfad Breadcrumbs Tab Laufwerke Statusleiste Kommandozeile Funktionstasten",
            "Versteckte Dateien Auswahl Markierung Ziffernblock Suche Tastatur Schnellfilter Ordner Maus",
            "Tastenbelegung Befehle Tastatur Shortcut Kürzel",
            "Schriftgröße Schriftart Segoe Arial Verdana",
            "Kopieren Verschieben NTFS Rechte Ordner Datum SFTP Geschwindigkeit Durchsatz parallel Übertragung Protokoll Log Auftragsverlauf Wiederherstellung",
            "Editor Programme Everything",
            "Zip 7z Archive Kompression Entpacken Zone"
        ];
        let hay=format!("{} {}",label,keywords.get(index as usize).unwrap_or(&"")).to_lowercase();
        query.split_whitespace().all(|word|hay.contains(&word.to_lowercase()))
    });
    window.on_filter(move |side, value| {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            let side = side as usize;
            let show_hidden = app.profile.show_hidden;
            app.set_active(side);
            if let Some(pattern) = value.strip_prefix('~')
                && let Err(e) = regex::RegexBuilder::new(pattern)
                    .case_insensitive(true)
                    .build()
            {
                app.status(format!("Ungültiger Filter · {e}"));
                return;
            }
            app.status("Bereit");
            app.panels[side]
                .current_mut()
                .filter(value.to_string(), show_hidden);
            app.publish(side);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_click_row(move |side, row, toggle, range, open| {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            let side = side as usize;
            let row = row as usize;
            let panel = &app.panels[side];
            if panel.loading
                || (panel.current().display_row(row).is_none() && !panel.current().parent_row(row))
            {
                return;
            }
            let open = if open {
                app.pointer_clicks.clear();
                true
            } else {
                app.is_pointer_double_click(side, row, toggle || range)
            };
            app.set_active(side);
            app.leave_tree_focus(side);
            app.current_mut().select_row(row, toggle, range);
            app.publish_cursor(side, true);
            if open {
                app.open_row(row);
            }
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_apply_settings(move |value, close| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().apply_settings(value, close);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_change_rate(move |value| {
        let Some(app) = weak.upgrade() else {
            return false;
        };
        let app = app.borrow();
        if let Ok(Some(limit)) = arco_app::network_transfer::parse_speed(&value)
            && app.transfers.pausable()
        {
            app.transfers.local_rate.store(limit, Ordering::Relaxed);
            app.ui().set_local_rate(limit.to_string().into());
            true
        } else {
            false
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_job_pause(move || {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().toggle_transfer_pause();
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_show_drives(move |side| {
        if let Some(app) = weak.upgrade() {
            app.borrow().show_drives(side as usize);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_choose_drive(move |value| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().choose_drive(Path::new(value.as_str()));
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_drive_letter(move |value| {
        let value = value.as_bytes();
        if let [letter] = value
            && letter.is_ascii_alphabetic()
            && let Some(app) = weak.upgrade()
        {
            let drive = format!("{}:\\", char::from(letter.to_ascii_uppercase()));
            return app.borrow_mut().choose_drive(Path::new(&drive));
        }
        false
    });
    let weak = Rc::downgrade(&app);
    window.on_context_row(move |side, row, extended| {
        let Some(app) = weak.upgrade() else { return };
        let Some(point) = arco_windows::cursor_screen() else {
            return;
        };
        queue_context_menu(&app, side as usize, row as usize, point, extended);
    });
    let weak = Rc::downgrade(&app);
    window.on_keyboard_context(move |x, y| {
        let Some(app) = weak.upgrade() else { return };
        let (side, row, point) = {
            let app = app.borrow();
            let Some((left, top, scale)) = window_origin(app.ui().window()) else {
                return;
            };
            (
                app.active,
                app.current().cursor,
                (
                    left + (x * scale).round() as i32,
                    top + (y * scale).round() as i32,
                ),
            )
        };
        queue_context_menu(&app, side, row, point, false);
    });
    let weak = Rc::downgrade(&app);
    window.on_drag_row(move |side, row| {
        let Some(app) = weak.upgrade() else { return };
        let side = side as usize;
        let (location, paths) = {
            let app = app.borrow();
            let tab = app.panels[side].current();
            (tab.location(), tab.drag_paths(row as usize))
        };
        if paths.is_empty() {
            return;
        }
        let weak = Rc::downgrade(&app);
        Timer::single_shot(Duration::ZERO, move || {
            let result = arco_windows::drag_files(&paths);
            let Some(app) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            match result {
                Ok(arco_windows::FileDragOutcome::NoConfirmedMove) => (),
                Ok(outcome) => {
                    if app.panels[side].current().location() == location {
                        app.refresh(side);
                    }
                    match outcome {
                        arco_windows::FileDragOutcome::MoveUnconfirmed => {
                            app.status("Das Ziel hat die Verschiebung nicht eindeutig bestätigt. Prüfe Quelle und Ziel.");
                        }
                        arco_windows::FileDragOutcome::MovePartiallyCompleted { completed, total } => {
                            app.status(format!("Das Ziel hat die Übertragung bestätigt. Arco konnte {completed} von {total} Quellen sicher entfernen."));
                        }
                        _ => ()
                    }
                }
                Err(error) => app.status(format!("Dateien ziehen: {error}")),
            }
        });
    });
    let weak = Rc::downgrade(&app);
    window.on_tree_row(move |side, index, operation| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .select_tree_row(side as usize, index as usize, operation);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_custom_button(move |bar, index| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().run_button(bar as usize, index as usize);
        }
    });
    keyboard::connect_editor(window, &app);
    let weak = Rc::downgrade(&app);
    window.on_browse_operation_target(move || -> SharedString {
        #[cfg(windows)]
        match arco_windows::sfx::folder(crate::locale::tr("Zielordner auswählen")) {
            Ok(Some(path)) => return display_path(&path).into(),
            Ok(None) => (),
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.borrow().status(error.to_string());
                }
            }
        }
        String::new().into()
    });
    let weak = Rc::downgrade(&app);
    window.on_search_configure(move |data, name, operation| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .configure_search(data, name.as_str(), operation);
        }
    });
    let weak = Rc::downgrade(&app);
    let mut modifiers = Default::default();
    window.window().on_winit_window_event(move |window, event| {
        let theme = match event {
            WindowEvent::ThemeChanged(theme) => Some(*theme),
            WindowEvent::Focused(true) | WindowEvent::Resized(_) => {
                window.with_winit_window(|native| native.theme()).flatten()
            }
            _ => None,
        };
        if let Some(theme) = theme
            && let Some(app) = weak.upgrade()
            && let Ok(mut app) = app.try_borrow_mut()
        {
            app.system_light = Some(theme == Theme::Light);
            if app.profile.system_theme {
                app.ui()
                    .global::<Colors>()
                    .set_light(app.effective_light_theme());
                app.publish(0);
                app.publish(1);
                app.update_search_theme();
            }
        }
        #[cfg(windows)]
        if matches!(event, WindowEvent::Resized(_) | WindowEvent::Focused(true)) {
            keyboard::ensure_native_hook(window, &weak);
        }
        if keyboard::window_key(&weak, event, &mut modifiers) {
            return EventResult::PreventDefault;
        }
        if let WindowEvent::DroppedFile(path) = event
            && let Some(app) = weak.upgrade()
            && let Ok(mut app) = app.try_borrow_mut()
        {
            let side = app.drop_side(window);
            app.drops
                .get_or_insert_with(|| (side, arco_windows::file_drop_action(), Vec::new()))
                .2
                .push(path.clone());
        }
        EventResult::Propagate
    });
    let weak = Rc::downgrade(&app);
    window.on_drop_tab(move |side, from, to| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .drop_tab(side as usize, from as usize, to as usize);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_select_tab(move |side, tab| {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            app.set_active(side as usize);
            app.select_tab(tab as usize);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_submit(move |value, second, option| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .submit(value.as_str(), second.as_str(), option);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_copy_review_text(move |text| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .report(arco_windows::copy_text(text.as_str()));
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_submit_multi_rename(move |mask, extension, search| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .submit_multi_rename(mask.as_str(), extension.as_str(), search);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_rename_edited(move || {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().edit_multi_rename();
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_diff_navigate(move |delta| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().navigate_comparison(delta);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_properties_action(move |action| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().properties_action(action);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_copy_property(move |value| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .report(arco_windows::copy_text(value.as_str()));
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_metadata_apply(move |form| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().submit_metadata_form(form);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_configuration_edit(move |action, index, form, item| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .edit_configuration(action, index, form, item);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_configuration_apply(move |form, item| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().submit_configuration(form, item);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_navigation_apply(move |form| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().submit_navigation_form(form);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_navigation_action(move |action, choice| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().navigation_action(action, choice);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_navigation_file(move |saving, initial| -> SharedString {
        #[cfg(windows)]
        match arco_windows::sfx::file(
            crate::locale::tr("Datei auswählen"),
            saving,
            initial.as_str(),
        ) {
            Ok(Some(path)) => return display_path(&path).into(),
            Ok(None) => (),
            Err(error) => {
                if let Some(app) = weak.upgrade() {
                    app.borrow()
                        .ui()
                        .set_navigation_notice(error.to_string().into());
                }
            }
        }
        String::new().into()
    });
    let weak = Rc::downgrade(&app);
    window.on_navigation_filter(move |query| {
        if let Some(app) = weak.upgrade() {
            app.borrow().filter_navigation(query.as_str());
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_copy_message(move |all| {
        if let Some(app) = weak.upgrade() {
            app.borrow().copy_message(all);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_text_draft_apply(move |form| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().submit_text_draft(form);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_duplicate_action(move |action, form, index| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().duplicate_action(action, form, index);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_rename_review_action(move |action, index| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().rename_review_action(action, index);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_search_result_action(move |action, index| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().search_result_action(action, index);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_utility_apply(move |form| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().submit_utility(form);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_utility_action(move |action| {
        if let Some(app) = weak.upgrade() {
            app.borrow().utility_action(action);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_permissions_apply(move |mode, owner, group, recursive| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().submit_ftp_permissions(
                mode.as_str(),
                owner.as_str(),
                group.as_str(),
                recursive,
            );
        }
    });
    window.on_permission_parse(|value| {
        metadata_edit::parse_mode(value.as_str()).map_or(-1, i32::from)
    });
    window.on_permission_format(|value| format!("{:03o}", value.clamp(0, 0o7777)).into());
    let weak = Rc::downgrade(&app);
    window.on_diff_options(move |ignore_case, ignore_whitespace, ignore_line_endings| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .update_comparison(arco_core::text_compare::Options {
                    ignore_case,
                    ignore_whitespace,
                    ignore_line_endings,
                });
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_diff_save(move |side, edited, text| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .save_comparison_change(side, edited, text.to_string());
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_viewer_control(move |operation, value, option| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .viewer_control(operation, value.as_str(), option);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_directory_loaded(move || {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().drain();
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_ftp_profile_select(move |index| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().select_ftp_profile(index);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_ftp_folder_select(move |index| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().select_ftp_folder(index);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_ftp_profile_operate(move |operation, data, password, token| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .operate_ftp_profile(&operation, data, &password, &token);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_ftp_profile_detect_proxy(move |address, security| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .detect_ftp_proxy(address.to_string(), security);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_transfer_preset_operate(move |operation, index, data| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut()
                .operate_transfer_preset(&operation, index, data);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_plugin_filter(move |query| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().filter_plugins(query.as_str());
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_plugin_operate(move |operation, index| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().operate_plugin(&operation, index);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_ftp_browse(move |operation, index| {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            let operation = if operation == "click" {
                let Some(directory) = app.ftp.as_ref().map(|view| view.directory.clone()) else {
                    return;
                };
                let Some(point) = arco_windows::cursor_screen() else {
                    return;
                };
                if !app.ftp_clicks.click(
                    (directory, index),
                    point,
                    Instant::now(),
                    arco_windows::is_double_click,
                ) {
                    return;
                }
                "open"
            } else {
                app.ftp_clicks.clear();
                operation.as_str()
            };
            app.browse_ftp(operation, index);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_sync_configure(move |data, preset, operation, left, right| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().configure_sync(
                data,
                preset.as_str(),
                operation,
                [left.as_str(), right.as_str()],
            );
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_sync_choose(move |index, action| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().choose_sync_action(index, action);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_sync_filter(move |filter| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().filter_sync(filter);
        }
    });
    let weak = Rc::downgrade(&app);
    window.on_sync_run(move |confirm_deletes| {
        if let Some(app) = weak.upgrade() {
            app.borrow_mut().run_sync(confirm_deletes);
        }
    });
    let weak = Rc::downgrade(&app);
    window.window().on_close_requested(move || {
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            if app.ui().get_settings_open()
                || matches!(
                    app.ui().get_dialog_kind().as_str(),
                    "text-draft"
                        | "configuration"
                        | "navigation-editor"
                        | "ftp-profiles"
                        | "multi-rename"
                        | "input"
                        | "transfer-presets"
                )
            {
                app.status("Bitte den offenen Dialog zuerst speichern oder schließen.");
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            if app.job.is_some() || app.transfers.pending_work() {
                app.status(
                    "Ein Auftrag läuft. Beende ihn über Abbrechen oder warte auf das Ergebnis.",
                );
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            if let Err(error) = app.save_active_workspace() {
                app.error("Arbeitsbereich speichern", &error.to_string());
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            if let Err(e) = app.save_checked() {
                app.dialog(
                    "confirm",
                    Pending::Product(product::Action::ExitUnsaved),
                    Dialog {
                        title: "Profil konnte nicht gespeichert werden",
                        description: &format!(
                            "{e} Abbrechen, um die Änderungen zu sichern oder erneut zu speichern."
                        ),
                        confirm_label: "Ohne Speichern schließen",
                        ..Default::default()
                    },
                );
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            for terminal in app.terminals.drain(..) {
                terminal.invoke_close_terminal();
            }
            for lister in app.listers.drain(..) {
                lister.window.invoke_close_lister();
            }
            app.close_separate_search();
        }
        slint::CloseRequestResponse::HideWindow
    });
    {
        let mut state = app.borrow_mut();
        window.set_drives(strings(
            arco_windows::drives().iter().map(|path| display_path(path)),
        ));
        if state.save_profile && !state.profile.disable_history {
            let tx = state.sender.clone();
            let profile = state.profile_path.clone();
            std::thread::spawn(move || {
                if transfer_queue::journal::has_interrupted(&profile) {
                    let _ = tx.send(Event::RecoveryAvailable);
                }
            });
        }
        if state.profile.check_updates {
            let tx = state.sender.clone();
            std::thread::spawn(move || {
                if let Ok(Some(update)) = product::processes::latest(&AtomicBool::new(false)) {
                    let _ = tx.send(Event::UpdateAvailable(update));
                }
            });
        }
        state.sync_shortcut_labels();
        state.sync_ui_settings();
        state.invalidate_wdx_columns();
        window.set_split_ratio(state.profile.split_ratio.clamp(0.37, 0.63));
        state.set_active(active);
        window.set_separate_tree_mode(i32::from(state.profile.separate_tree_mode.min(2)));
        state.refresh_both();
        if let Some(error) = profile_error {
            state.status(format!("Profil konnte nicht gelesen werden: {error}"));
        } else if let Some(error) = ignore_error {
            state.status(format!(
                "Ignorierliste konnte nicht gelesen werden: {error}"
            ));
        }
        let weak = Rc::downgrade(&app);
        state
            .timer
            .start(TimerMode::Repeated, Duration::from_millis(30), move || {
                if let Some(app) = weak.upgrade() {
                    app.borrow_mut().drain();
                }
            });
        let window = window.as_weak();
        let weak = Rc::downgrade(&app);
        state
            .drive_timer
            .start(TimerMode::Repeated, Duration::from_secs(2), move || {
                if let Some(window) = window.upgrade() {
                    let drives: Vec<_> = arco_windows::drives()
                        .iter()
                        .map(|path| SharedString::from(display_path(path)))
                        .collect();
                    if !window.get_drives().iter().eq(drives.iter().cloned()) {
                        window.set_drives(ModelRc::new(VecModel::from(drives)));
                    }
                }
                if let Some(app) = weak.upgrade() {
                    app.borrow_mut().poll_tc_drive_views();
                }
            });
    }
    app
}

fn window_origin(window: &slint::Window) -> Option<(i32, i32, f32)> {
    window
        .with_winit_window(|native| {
            let position = native.inner_position().ok()?;
            Some((position.x, position.y, native.scale_factor() as f32))
        })
        .flatten()
}

fn queue_context_menu(
    app: &Rc<RefCell<App>>,
    side: usize,
    row: usize,
    point: (i32, i32),
    extended: bool,
) {
    let paths = {
        let mut app = app.borrow_mut();
        if app.context_menu_open || app.panels[side].loading {
            return;
        }
        if !app.panels[side].current().is_local() && app.panels[side].current().shell.is_none() {
            if app.panels[side].current().display_row(row).is_none() {
                return;
            }
            app.set_active(side);
            app.current_mut().focus_context_row(row);
            app.publish(side);
            if app.current().ftp.is_some() {
                app.ftp_panel_context_dialog();
            } else if app.current().wfx.is_some() {
                app.wfx_context_dialog();
            } else {
                app.archive_context_dialog();
            }
            return;
        }
        let tab = app.panels[side].current_mut();
        let paths = if tab.shell.is_some() {
            let Some(entry) = tab.display_row(row) else {
                return;
            };
            let paths = vec![entry.path.clone()];
            tab.focus_context_row(row);
            paths
        } else {
            tab.context_paths(row)
        };
        if paths.is_empty() {
            return;
        }
        app.context_menu_open = true;
        app.pointer_clicks.clear();
        app.set_active(side);
        app.publish(side);
        paths
    };
    let weak = Rc::downgrade(app);
    // The native popup runs a message loop. Release the application borrow first.
    Timer::single_shot(Duration::ZERO, move || {
        let result = arco_windows::show_context_menu(&paths, point, extended);
        if let Some(app) = weak.upgrade() {
            let mut app = app.borrow_mut();
            app.context_menu_open = false;
            match result {
                Ok(true) => app.refresh_both(),
                Ok(false) => (),
                Err(error) => app.status(format!("Windows-Kontextmenü: {error}")),
            }
        }
    });
}

impl App {
    pub(crate) fn effective_light_theme(&self) -> bool {
        if self.profile.system_theme {
            self.system_light.unwrap_or(self.profile.light_mode)
        } else {
            self.profile.light_mode
        }
    }

    pub fn sync_ui_settings(&self) {
        let profile = &self.profile;
        let layout = &profile.layout;
        let ui = self.ui();
        ui.global::<Colors>()
            .set_accent_index(profile.accent.into());
        let mut settings = SettingsData {
            check_updates: profile.check_updates,
            keep_history: !profile.disable_history,
            density: profile.density.min(2).into(),
            accent_index: profile.accent.min(3).into(),
            toolbar: layout.toolbar,
            panel_toolbar: layout.panel_toolbar,
            drive_buttons: layout.drive_buttons,
            drive_list: layout.drive_list,
            folder_tabs: layout.folder_tabs,
            current_path: layout.current_path,
            breadcrumbs: layout.breadcrumbs,
            history_buttons: layout.history_buttons,
            column_headers: layout.column_headers,
            panel_status: layout.panel_status,
            command_line: layout.command_line,
            function_keys: layout.function_keys,
            numpad_folders: layout.numpad_folders,
            quick_find_start: match layout.quick_find_start {
                profile::QuickFindStart::Shortcut => 0,
                profile::QuickFindStart::Typing => 1,
                profile::QuickFindStart::Alt => 2,
                profile::QuickFindStart::CtrlAlt => 3,
            },
            stacked: profile.stacked,
            light: profile.light_mode,
            system_theme: profile.system_theme,
            show_hidden: profile.show_hidden,
            list_font: match profile.list_font {
                ListFont::SegoeUi => 0,
                ListFont::Arial => 1,
                ListFont::Verdana => 2,
            },
            list_font_size: FILE_FONT_SIZES
                .iter()
                .position(|&size| size == profile.list_font_size)
                .unwrap_or(1) as i32,
            language: crate::locale::LANGUAGES
                .iter()
                .position(|language| *language == profile.language)
                .unwrap_or_default() as i32,
            editor: settings::path_label(profile.editor.as_deref()).into(),
            everything: settings::path_label(profile.everything_cli.as_deref()).into(),
            transfer_rate: profile.transfer_rate_kib.to_string().into(),
            parallel_network_transfers: profile.parallel_network_transfers.to_string().into(),
            parallel_network_files: profile.parallel_network_files,
            parallel_sftp_minimum: profile.parallel_sftp_minimum_kib.to_string().into(),
            transfer_log: settings::path_label(profile.transfer_log.as_deref()).into(),
            transfer_comments: profile.transfer_descriptions,
            archives: settings::archive_draft(profile.archives),
            ntfs: settings::ntfs_draft(profile.transfer_ntfs),
        };
        ui.set_settings_current(settings.clone());
        settings.toolbar |= !self.buttonbar_switches[0].is_empty();
        settings.panel_toolbar |= !self.buttonbar_switches[1].is_empty();
        ui.set_settings(settings);
        ui.global::<Colors>()
            .set_light(self.effective_light_theme());
        self.update_search_theme();
        self.apply_color_settings();
        ui.set_stacked(profile.stacked);
        self.publish_buttonbars();
    }

    pub fn set_hidden(&mut self, show: bool) {
        if self.profile.show_hidden == show {
            return;
        }
        self.profile.show_hidden = show;
        for side in 0..2 {
            for tab in &mut self.panels[side].tabs {
                if tab.loaded {
                    tab.filter(tab.filter.clone(), show);
                }
            }
            self.publish(side);
            if self.panels[side].current().shell.is_some() {
                self.refresh(side);
            } else {
                self.invalidate_tree(side);
            }
        }
    }

    fn show_drives(&self, side: usize) {
        let drives = arco_windows::drives();
        let Some(panel) = self.panels.get(side) else {
            return;
        };
        let root = panel.current().path.ancestors().last();
        let selected = drives
            .iter()
            .position(|path| {
                root.is_some_and(|root| {
                    display_path(root).eq_ignore_ascii_case(&display_path(path))
                })
            })
            .unwrap_or(0);
        let ui = self.ui();
        ui.set_drives(strings(drives.iter().map(|path| display_path(path))));
        ui.set_drive_selection(selected as i32);
        ui.set_drive_side(side as i32);
    }

    fn choose_drive(&mut self, drive: &Path) -> bool {
        let ui = self.ui();
        let side = ui.get_drive_side() as usize;
        if side >= self.panels.len() || !arco_windows::drives().iter().any(|path| path == drive) {
            return false;
        }
        ui.set_drive_side(-1);
        self.set_active(side);
        self.load(side, drive.to_path_buf(), Navigation::Jump);
        ui.invoke_focus_panels();
        true
    }

    fn is_pointer_double_click(&mut self, side: usize, row: usize, modified: bool) -> bool {
        if modified {
            self.pointer_clicks.clear();
            return false;
        }
        let Some(point) = arco_windows::cursor_screen() else {
            return false;
        };
        self.pointer_clicks.click(
            (
                side,
                self.panels[side].current().location(),
                row,
                self.panels[side]
                    .current()
                    .display_row(row)
                    .map(|entry| entry.path.clone()),
            ),
            point,
            Instant::now(),
            arco_windows::is_double_click,
        )
    }

    pub fn ui(&self) -> MainWindow {
        self.window
            .upgrade()
            .expect("window outlives app callbacks")
    }

    pub fn status(&self, text: impl Into<SharedString>) {
        self.ui()
            .set_status(crate::locale::message(text.into().as_str()).as_ref().into());
    }

    pub fn set_active(&mut self, side: usize) {
        self.active = side.min(1);
        self.ui().set_active_panel(self.active as i32);
        if self.ui().get_full_panel() >= 0 {
            self.ui().set_full_panel(self.active as i32);
        }
    }

    pub fn current(&self) -> &Tab {
        self.panels[self.active].current()
    }

    pub fn current_mut(&mut self) -> &mut Tab {
        self.panels[self.active].current_mut()
    }

    pub fn target(&self) -> &Path {
        &self.panels[1 - self.active].current().path
    }

    pub fn publish(&self, side: usize) {
        self.ui().set_navigation_linked(self.navigation_linked());
        self.panels[side].current().sync_tags(&self.profile.tags);
        let mut data = self.panels[side].snapshot(self.effective_light_theme());
        self.publish_columns(side, &mut data);
        self.publish_view_icons(side, &mut data);
        if side == 0 {
            self.ui().set_left(data);
        } else {
            self.ui().set_right(data);
        }
        self.publish_cursor(side, true);
        self.publish_busy(side);
        self.publish_tree(side);
    }

    pub fn publish_cursor(&self, side: usize, selection_changed: bool) {
        let ui = self.ui();
        let tab = self.panels[side].current();
        if side == 0 {
            ui.set_left_cursor(tab.cursor_display());
            if selection_changed {
                ui.set_left_summary(tab.summary().into());
            }
        } else {
            ui.set_right_cursor(tab.cursor_display());
            if selection_changed {
                ui.set_right_summary(tab.summary().into());
            }
        }
    }

    fn publish_busy(&self, side: usize) {
        let ui = self.ui();
        if side == 0 {
            ui.set_left_busy(self.panels[side].loading);
        } else {
            ui.set_right_busy(self.panels[side].loading);
        }
    }

    pub fn save(&mut self) {
        if let Err(e) = self.save_checked() {
            self.error("Profil speichern", &e.to_string());
        }
    }
    fn save_checked(&mut self) -> io::Result<()> {
        if !self.save_profile {
            return Ok(());
        }
        self.profile.panels = [self.panels[0].saved(), self.panels[1].saved()];
        self.profile.active_panel = self.active;
        self.profile.split_ratio = self.ui().get_split_ratio();
        crate::window_placement::capture(self.ui().window(), &mut self.profile.window_placement);
        self.profile.save(&self.profile_path)
    }

    fn profile_snapshot(&self) -> Profile {
        let mut snapshot = self.profile.clone();
        snapshot.panels = self.panels.each_ref().map(Panel::saved);
        snapshot.active_panel = self.active;
        snapshot.split_ratio = self.ui().get_split_ratio();
        crate::window_placement::capture(self.ui().window(), &mut snapshot.window_placement);
        snapshot
    }

    pub fn select_tab(&mut self, index: usize) {
        let panel = &mut self.panels[self.active];
        if index >= panel.tabs.len() {
            return;
        }
        if index == panel.tab {
            if !self.refresh_deferred_tab(self.active) {
                self.return_to_tab_base();
            }
            return;
        }
        panel.tab = index;
        self.pending_navigation_link = None;
        panel.loading = false;
        panel.pending_parent = None;
        panel.request = 0;
        self.waiting_loads[self.active] = None;
        if let Some(cancel) = &self.loader_cancel[self.active] {
            cancel.store(true, Ordering::Relaxed);
        }
        self.publish(self.active);
        if !self.return_to_tab_base() && (!self.current().loaded || !self.current().is_local()) {
            self.refresh(self.active);
        }
    }

    pub fn navigate_text(&mut self, value: &str) {
        let value = value.trim().trim_matches('"');
        if value.is_empty() {
            return;
        }
        if cfg!(windows) && ShellLocation::is_address(value) {
            self.open_shell_panel(self.active, value);
            return;
        }
        if let Some(wfx) = self.current().wfx.clone()
            && !Path::new(value).is_absolute()
            && !(value.len() == 2 && value.as_bytes().get(1) == Some(&b':'))
        {
            self.navigate_wfx(wfx, value);
            return;
        }
        if let Some(ftp) = self.current().ftp.as_ref()
            && !Path::new(value).is_absolute()
            && !(value.len() == 2 && value.as_bytes().get(1) == Some(&b':'))
        {
            let location = ftp.location.clone();
            self.navigate_ftp_text(location, value);
            return;
        }
        if let Some((archive, folder)) = value.split_once("::") {
            let archive = self.current().path.join(archive);
            let folder = PathBuf::from(folder.trim_start_matches(['/', '\\']));
            if archive_view::is_openable(&archive) && !folder.has_root() {
                self.load_location(
                    self.active,
                    Location::Archive {
                        file: archive,
                        folder,
                    },
                    Navigation::Jump,
                );
            } else {
                self.status("Ungültiger Archivpfad.");
            }
            return;
        }
        let mut path = PathBuf::from(value);
        if path.as_os_str().is_empty() {
            return;
        }
        #[cfg(windows)]
        if value.as_bytes().get(1) == Some(&b':') && value.len() == 2 {
            path.push("\\");
        }
        if path.is_relative() {
            if self.current().archive.is_some() {
                let mut location = self.current().location();
                for component in path.components() {
                    match component {
                        std::path::Component::CurDir => (),
                        std::path::Component::ParentDir => {
                            if let Some(parent) = location.parent() {
                                location = parent;
                            }
                        }
                        std::path::Component::Normal(name) => match &mut location {
                            Location::Local(path) => path.push(name),
                            Location::Archive { folder, .. } => folder.push(name),
                            Location::Ftp(_) | Location::Wfx(_) | Location::Shell(_) => return,
                        },
                        _ => return,
                    }
                }
                self.load_location(self.active, location, Navigation::Jump);
                return;
            }
            path = self.current().path.join(path);
        }
        self.load(self.active, path, Navigation::Jump);
    }

    pub fn open_path(&mut self, path: &Path) {
        if path.is_dir() {
            self.load(self.active, path.to_path_buf(), Navigation::Jump);
        } else if let Some(result) = self.open_internal_association(path) {
            self.report(result);
        } else if archive_view::is_supported(path) {
            self.open_archive(path.to_path_buf());
        } else if let Err(error) = arco_windows::open(path) {
            self.status(format!("Öffnen: {error}"));
        }
    }

    pub fn go_up(&mut self) {
        if let Some(parent) = self.panels[self.active].next_parent() {
            self.load_location(self.active, parent, Navigation::Up);
        }
    }

    pub fn open_row(&mut self, row: usize) {
        if self.panels[self.active].loading {
            return;
        }
        if self.open_deferred_tab() {
            return;
        }
        let tab = self.current();
        if tab.parent_row(row) {
            self.go_up();
        } else if tab.shell.is_some() {
            self.open_shell_panel_row(row);
        } else if tab.wfx.is_some() {
            self.open_wfx_row(row);
        } else if let Some(ftp) = &tab.ftp {
            if let Some(entry) = tab
                .display_row(row)
                .and_then(|entry| ftp.entry(&entry.path))
            {
                let (location, entry) = (ftp.location.clone(), entry.clone());
                self.open_ftp_entry(location, entry);
            }
        } else if let Some(archive) = tab.archive.as_ref() {
            if let Some(entry) = tab.display_row(row) {
                let member = entry.path.clone();
                if entry.kind == Kind::Directory {
                    self.load_location(
                        self.active,
                        Location::Archive {
                            file: archive.file.clone(),
                            folder: member,
                        },
                        Navigation::Jump,
                    );
                } else {
                    self.archive_preview_dialog(member, false);
                }
            }
        } else if let Some(entry) = tab.row(row) {
            let path = entry.path.clone();
            if entry.kind == Kind::Other {
                self.status("Nicht unterstützter Dateityp.");
            } else {
                self.open_path(&path);
            }
        }
    }

    pub fn refresh(&mut self, side: usize) {
        self.invalidate_tree(side);
        if self.refresh_deferred_tab(side) {
            return;
        }
        self.load_location(
            side,
            self.panels[side].current().location(),
            Navigation::Refresh,
        );
    }

    pub fn refresh_both(&mut self) {
        self.refresh(0);
        self.refresh(1);
    }

    pub fn load(&mut self, side: usize, target: PathBuf, navigation: Navigation) {
        self.load_location(side, Location::Local(target), navigation);
    }

    pub fn load_location(&mut self, side: usize, target: Location, navigation: Navigation) {
        self.load_location_with_password(side, target, navigation, None);
    }

    pub(crate) fn load_location_with_password(
        &mut self,
        side: usize,
        target: Location,
        mut navigation: Navigation,
        password: Option<crate::panel::ArchivePassword>,
    ) {
        if let Location::Wfx(location) = &target
            && !self.wfx_enabled(&location.plugin)
        {
            self.status("Dieses WFX-Plugin ist deaktiviert oder wurde entfernt.");
            return;
        }
        if !matches!(navigation, Navigation::Refresh) {
            self.pending_navigation_link = None;
        }
        let panel = &mut self.panels[side];
        let password = password.or_else(|| match (&target, &panel.current().archive) {
            (Location::Archive { file, .. }, Some(archive)) if file == &archive.file => {
                archive.password.clone()
            }
            _ => None,
        });
        let cached = match (&target, &panel.current().archive, &navigation) {
            (Location::Archive { file, .. }, Some(archive), mode)
                if file == &archive.file && !matches!(mode, Navigation::Refresh) =>
            {
                Some(archive.catalog.clone())
            }
            _ => None,
        };
        if panel.current().options.lock == TabLock::Fixed
            && !matches!(navigation, Navigation::Refresh)
            && panel.current().location() != target
        {
            panel.tabs.push(Tab::new(panel.current().path.clone()));
            panel.tab = panel.tabs.len() - 1;
            if matches!(navigation, Navigation::Back | Navigation::Forward) {
                navigation = Navigation::Jump;
            }
        }
        self.next_request += 1;
        panel.request = self.next_request;
        panel.loading = true;
        panel.pending_parent = matches!(navigation, Navigation::Up).then(|| target.clone());
        let request = DirectoryRequest {
            id: panel.request,
            target,
            navigation,
            cached,
            password,
            comments: panel.current().shows_comments() || self.profile.views.needs_comments(),
            hidden: self.profile.show_hidden,
        };
        if panel.current().loaded {
            self.publish_busy(side);
        } else {
            self.publish(side);
        }
        if let Some(cancel) = &self.loader_cancel[side] {
            cancel.store(true, Ordering::Relaxed);
            self.waiting_loads[side] = Some(request);
        } else {
            self.spawn_loader(side, request);
        }
    }

    fn spawn_loader(&mut self, side: usize, request: DirectoryRequest) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.loader_cancel[side] = Some(cancel.clone());
        let sender = self.sender.clone();
        let window = self.window.clone();
        std::thread::spawn(move || {
            let DirectoryRequest {
                id,
                mut target,
                navigation,
                cached,
                password,
                comments,
                hidden,
            } = request;
            let job = JobContext {
                archives: Default::default(),
                cancel,
                sender: sender.clone(),
            };
            let directory = load_directory(
                &mut target,
                cached,
                password,
                comments,
                hidden,
                matches!(navigation, Navigation::Refresh),
                &job,
            )
            .map(Box::new);
            if sender
                .send(Event::Load {
                    side,
                    id,
                    target,
                    navigation,
                    directory,
                })
                .is_ok()
            {
                let _ = window.upgrade_in_event_loop(|window| window.invoke_directory_loaded());
            }
        });
    }

    pub fn start_job(
        &mut self,
        label: &str,
        refresh: bool,
        work: impl FnOnce(JobContext) -> io::Result<Outcome> + Send + 'static,
    ) {
        self.start_job_with_detail(label, refresh, None, work);
    }

    pub(crate) fn start_operation_job(
        &mut self,
        label: &str,
        refresh: bool,
        description: JobDescription,
        work: impl FnOnce(JobContext) -> io::Result<Outcome> + Send + 'static,
    ) {
        self.start_job_with_detail(label, refresh, Some(description), work);
    }

    pub(crate) fn start_delete_job(
        &mut self,
        label: &str,
        detail: String,
        work: impl FnOnce(JobContext) -> io::Result<Outcome> + Send + 'static,
    ) {
        self.start_operation_job(
            label,
            true,
            JobDescription {
                kind: crate::OperationKind::Delete,
                detail,
                ..Default::default()
            },
            work,
        );
    }

    fn start_job_with_detail(
        &mut self,
        label: &str,
        refresh: bool,
        description: Option<JobDescription>,
        work: impl FnOnce(JobContext) -> io::Result<Outcome> + Send + 'static,
    ) {
        if self.job.is_some() {
            self.status("Ein Auftrag läuft bereits.");
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let sender = self.sender.clone();
        self.job = Some(cancel.clone());
        self.job_progress = job_progress::Tracker::default();
        self.progress_feed = None;
        let ui = self.ui();
        let expanded = description.is_some();
        let description = description.unwrap_or_default();
        ui.set_job_title(crate::locale::tr(label).into());
        ui.set_job_status(crate::locale::message(&description.detail).as_ref().into());
        ui.set_job_origin(description.origin.into());
        ui.set_job_target(description.target.into());
        ui.set_job_metrics(Default::default());
        ui.set_job_progress(-1.0);
        ui.set_job_cancelling(false);
        ui.set_job_expanded(expanded);
        ui.set_job_active(true);
        ui.set_job_kind(description.kind);
        ui.set_job_pausable(self.transfers.pausable());
        ui.set_job_paused(false);
        let language = self.profile.language;
        let archives = self.profile.archives;
        std::thread::spawn(move || {
            crate::locale::worker_language(language);
            let context = JobContext {
                archives,
                cancel,
                sender: sender.clone(),
            };
            let outcome = work(context).map_err(|error| {
                if error.kind() == io::ErrorKind::Interrupted {
                    "Auftrag abgebrochen.".into()
                } else {
                    error.to_string()
                }
            });
            let _ = sender.send(Event::Finished { outcome, refresh });
        });
    }

    fn drain(&mut self) {
        self.terminals.retain(|window| window.window().is_visible());
        self.listers
            .retain(|lister| lister.window.window().is_visible());
        let mut preview_failed = None;
        self.plugin_previews
            .retain_mut(|(name, host)| match host.try_wait() {
                Ok(None) => true,
                result => {
                    if !matches!(result, Ok(Some(status)) if status.success()) {
                        preview_failed = Some(name.clone());
                    }
                    false
                }
            });
        if let Some(name) = preview_failed {
            self.status(format!("WLX-Plugin „{name}“ wurde unerwartet beendet."));
        }
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                Event::Load {
                    side,
                    id,
                    target,
                    navigation,
                    directory,
                } => {
                    self.loader_cancel[side] = None;
                    self.loaded(side, id, target, navigation, directory);
                    if let Some(request) = self.waiting_loads[side].take() {
                        self.spawn_loader(side, request);
                    }
                }
                Event::ProgressFeed(feed) => {
                    if self.job.is_some() {
                        self.progress_feed = Some(feed);
                    }
                }
                Event::Progress {
                    detail,
                    fraction,
                    sample,
                } => {
                    let ui = self.ui();
                    if !ui.get_job_cancelling() {
                        ui.set_job_status(crate::locale::message(&detail).as_ref().into());
                        ui.set_job_progress(fraction);
                        if let Some(sample) = sample {
                            self.job_progress.update(sample);
                        } else {
                            self.job_progress.unmeasured();
                        }
                    }
                }
                Event::RecoveryAvailable=>self.remember_information("Unterbrochene Übertragung","Im Menü Dateien unter Auftragsverlauf und Wiederherstellung kannst du den Auftrag prüfen, erneut vorbereiten oder aus dem Verlauf entfernen."),
                Event::UpdateAvailable(update) => {if self.profile.check_updates { self.completed(Outcome::Release(update)); }},
                Event::PluginPrompt(ticket) => self.plugin_prompts.push_back(ticket),
                Event::SshChallenge(challenge) => self.ssh_challenges.push_back(challenge),
                #[cfg(windows)]
                Event::SshTerminalError(error) => self.status(error),
                Event::TransferConflict(ticket) => self.transfers.prompts.push_back(ticket),
                Event::WdxValues(values) => self.apply_wdx_values(values),
                Event::WfxDefaultView(path, columns) => self.apply_wfx_default_view(path, columns),
                Event::ViewIcon(key, image) => self.apply_view_icon(key, image),
                Event::Thumbnails(loaded) => self.apply_thumbnails(loaded),
                Event::TreeLoaded(loaded) => self.tree_loaded(loaded),
                Event::SeparateSearch(id, action) => self.separate_search_action(id, *action),
                Event::NetworkPublished(0, 0) => self.status("Ordnerüberwachung läuft."),
                Event::NetworkPublished(count, 0) => self.status(format!(
                    "Ordnerüberwachung · {count} Einträge veröffentlicht"
                )),
                Event::NetworkPublished(0, count) => self.status(format!(
                    "Ordnerüberwachung · {count} Dateien auf dem Server gelöscht."
                )),
                Event::NetworkPublished(uploaded, deleted) => self.status(format!(
                    "Ordnerüberwachung · {uploaded} Einträge veröffentlicht, {deleted} Dateien gelöscht."
                )),
                Event::NetworkWatchEnded(result) => {
                    self.network_watch = None;
                    match result {
                        Ok(()) => self.status("Ordnerüberwachung beendet."),
                        Err(error) => self.error("Ordnerüberwachung beendet", &error),
                    }
                }
                Event::QuickPreview(target, result) => {
                    self.quick_running = false;
                    let cancelled = self
                        .quick_cancel
                        .take()
                        .is_some_and(|cancel| cancel.load(Ordering::Relaxed));
                    if !cancelled
                        && self.quick_requested.as_ref() == Some(&target)
                        && self.quick_target().as_ref() == Some(&target)
                    {
                        self.quick_ready = true;
                        self.accept_quick_result(result);
                    }
                }
                Event::Finished { outcome, refresh } => {
                    self.progress_feed = None;
                    self.job = None;
                    self.finish_virtual_transfer();
                    let ui = self.ui();
                    let restore_focus = ui.get_job_activity_open();
                    ui.set_job_active(false);
                    ui.set_job_expanded(false);
                    if restore_focus {
                        ui.invoke_focus_panels();
                    }
                    if refresh {
                        self.refresh_both();
                    }
                    match outcome {
                        Ok(outcome) => self.completed(outcome),
                        Err(error) if ui.get_job_kind() == crate::OperationKind::Utility => {
                            if ui.get_dialog_kind() == "utility" {
                                ui.set_utility_state(crate::UtilityState {
                                    notice: crate::locale::message(&error).as_ref().into(),
                                    ..Default::default()
                                });
                            } else if ui.get_job_cancelling() {
                                self.status(error);
                            } else {
                                self.error("Dateiwerkzeug", &error);
                            }
                        }
                        Err(error) if ui.get_job_kind() == crate::OperationKind::Compare => {
                            if ui.get_dialog_kind() == "text-comparison" {
                                ui.set_diff_notice(crate::locale::message(&error).as_ref().into());
                            } else if ui.get_job_cancelling() {
                                self.status(error);
                            } else {
                                self.error("Vergleich fehlgeschlagen", &error);
                            }
                        }
                        Err(error) if ui.get_dialog_kind() == "viewer" => {
                            ui.set_viewer_notice(crate::locale::message(&error).as_ref().into());
                        }
                        Err(error)
                            if ui.get_job_kind() == crate::OperationKind::Rename
                                && self.rename_draft.is_some() =>
                        {
                            self.restore_rename_draft(&error)
                        }
                        Err(error)
                            if matches!(
                                ui.get_job_kind(),
                                crate::OperationKind::Ftp | crate::OperationKind::Plugin
                            ) && ui.get_dialog_kind().is_empty()
                                && !ui.get_job_cancelling() =>
                        {
                            self.error("Auftrag fehlgeschlagen", &error)
                        }
                        Err(error) if ui.get_job_cancelling() => self.status(error),
                        Err(error) => self.error("Auftrag fehlgeschlagen", &error),
                    }
                    self.finish_wdx_sort_attempt();
                    if ui.get_dialog_kind() == "transfer-manager" {
                        self.publish_transfer_manager();
                    }
                }
            }
        }
        self.drain_network_transfers();
        self.open_next_plugin_prompt();
        self.open_next_ssh_challenge();
        self.open_next_transfer_conflict();
        self.advance_transfers();
        self.poll_ftp_drafts();
        self.refresh_ftp_edit_status();
        if self.job.is_some() {
            let ui = self.ui();
            if let Some(feed) = &self.progress_feed {
                if let Ok(mut latest) = feed.lock() {
                    if let Some(sample) = latest.take() {
                        if !ui.get_job_cancelling() {
                            if ui.get_job_kind() == crate::OperationKind::Utility {
                                ui.set_job_progress(
                                    sample
                                        .total
                                        .filter(|&total| total > 0)
                                        .map_or(-1.0, |total| {
                                            (sample.completed.min(total) as f64 / total as f64)
                                                as f32
                                        }),
                                );
                                self.job_progress.update_source(sample);
                            } else {
                                ui.set_job_progress(-1.0);
                                self.job_progress.update(sample);
                            }
                        }
                    }
                }
            }
            let paused = self.transfers.paused();
            let waiting = matches!(
                &self.pending,
                Some(
                    Pending::TransferConflict(_) | Pending::WfxPrompt(_) | Pending::SshChallenge(_)
                )
            );
            ui.set_job_paused(paused);
            if let Some(metrics) = self.job_progress.render(paused, waiting, ui.get_job_kind()) {
                ui.set_job_metrics(metrics);
            }
        }
        self.update_separate_search_progress();
        self.poll_view_lifecycle();
        self.update_wdx_columns();
        self.update_thumbnails();
        self.update_trees();
        self.update_quick_preview();
        if let Some((side, action, paths)) = self.drops.take() {
            if self.ui().get_dialog_kind().is_empty()
                && !self.ui().get_settings_open()
                && self.ui().get_drive_side() < 0
                && self.job.is_none()
            {
                self.set_active(side);
                if !self.current().is_local() {
                    self.status("Wechsle für Drag-and-drop in einen lokalen Zielordner.");
                } else {
                    let target = self.current().path.clone();
                    match action {
                        arco_windows::FileDropAction::Copy => {
                            self.transfer_dialog(paths, target, Transfer::Copy)
                        }
                        arco_windows::FileDropAction::Move => {
                            self.transfer_dialog(paths, target, Transfer::Move)
                        }
                        arco_windows::FileDropAction::Link => {
                            self.create_dropped_shortcuts(paths, target)
                        }
                    }
                }
            } else {
                self.status(
                    "Schließe den Dialog oder beende den laufenden Auftrag vor dem Ablegen.",
                );
            }
        }
        self.update_wdx_sort();
        self.flush_notices();
        self.flush_deferred_results();
    }

    fn create_dropped_shortcuts(&mut self, paths: Vec<PathBuf>, target: PathBuf) {
        self.start_job("Verknüpfungen erstellen …", true, move |job| {
            let mut report = files::TransferReport::default();
            for path in paths {
                if job.cancel.load(Ordering::Relaxed) {
                    report.cancelled = true;
                    break;
                }
                let result = (|| {
                    let mut name = path
                        .file_name()
                        .ok_or(io::ErrorKind::InvalidInput)?
                        .to_os_string();
                    name.push(".lnk");
                    let name = files::leaf_name(&name)?;
                    arco_windows::create_shortcut(&path, &target.join(name))
                })();
                match result {
                    Ok(()) => report.completed += 1,
                    Err(error) => report
                        .errors
                        .push(format!("{}: {error}", display_path(&path))),
                }
            }
            Ok(Outcome::Report("Verknüpfungen erstellt".into(), report))
        });
    }

    pub fn toggle_quick_preview(&mut self) {
        self.stop_quick_plugin();
        self.quick_open = !self.quick_open;
        if self.quick_open {
            self.ui().set_full_panel(-1);
        }
        self.quick_requested = None;
        self.quick_ready = false;
        let ui = self.ui();
        ui.set_quick_open(self.quick_open);
        ui.set_quick_title("".into());
        ui.set_quick_image(slint::Image::default());
        ui.set_quick_text("Wähle eine Datei im aktiven Fenster.".into());
        ui.set_quick_note("".into());
    }

    fn quick_target(&self) -> Option<QuickTarget> {
        if !self.quick_open || self.panels[self.active].loading {
            return None;
        }
        let tab = self.current();
        if tab.ftp.is_some() || tab.wfx.is_some() {
            return None;
        }
        let entry = tab
            .display_row(tab.cursor)
            .filter(|entry| entry.kind == Kind::File)?;
        let path = if tab.shell.is_some() {
            tab.shell_entries.get(&entry.path)?.path.clone()?
        } else {
            entry.path.clone()
        };
        Some(QuickTarget {
            path,
            modified: entry.modified,
            size: entry.size,
            archive: tab.archive.as_ref().map(|archive| {
                (
                    archive.file.clone(),
                    self.panels[self.active].request,
                    entry.attributes & 0x4000 != 0,
                )
            }),
        })
    }

    fn update_quick_preview(&mut self) {
        let target = self.quick_target();
        if self.quick_requested != target {
            self.stop_quick_plugin();
            self.quick_skip_plugin = false;
            self.quick_requested = target.clone();
            self.quick_ready = false;
            let ui = self.ui();
            ui.set_quick_image(slint::Image::default());
            ui.set_quick_note("".into());
            if let Some(target) = &target {
                let name = target.path.file_name().unwrap_or(target.path.as_os_str());
                ui.set_quick_title(name.to_string_lossy().as_ref().into());
                ui.set_quick_text("Vorschau wird geladen …".into());
            } else {
                ui.set_quick_title("".into());
                ui.set_quick_text("Wähle eine Datei im aktiven Fenster.".into());
            }
        }
        self.position_quick_plugin();
        if !self.quick_running
            && !self.quick_ready
            && let Some(target) = target
        {
            self.quick_running = true;
            let cancel = Arc::new(AtomicBool::new(false));
            self.quick_cancel = Some(cancel.clone());
            let plugin = self.quick_plugin(&target);
            let sender = self.sender.clone();
            std::thread::spawn(move || {
                let mut plugin_error = None;
                if let Some((plugins, parent)) = plugin {
                    let file = arco_core::plugin::WlxFile::read(&target.path, &cancel);
                    for plugin in plugins {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let detection =
                            arco_core::plugin::WlxDetection::for_registration(&plugin, &cancel);
                        let accepted = match (&file, detection) {
                            (Ok(file), Ok(rule)) => {
                                rule.matches(file, false)
                                    && (!preview::internal_multimedia(&target.path)
                                        || rule.multimedia)
                            }
                            (_, Err(error)) => {
                                plugin_error =
                                    Some(format!("WLX-Plugin „{}“ · {error}", plugin.name));
                                false
                            }
                            _ => false,
                        };
                        if !accepted {
                            continue;
                        }
                        match arco_core::plugin::detected_embedded_view(
                            &plugin.path,
                            &target.path,
                            parent,
                            &cancel,
                        ) {
                            Ok((host, window)) => {
                                let preview =
                                    wlx::EmbeddedPreview::new(plugin.name, parent, window, host);
                                let _ = sender.send(Event::QuickPreview(
                                    target,
                                    wlx::QuickResult::Embedded(Box::new(preview)),
                                ));
                                return;
                            }
                            Err(error) if !cancel.load(Ordering::Relaxed) => {
                                plugin_error =
                                    Some(format!("WLX-Plugin „{}“ · {error}", plugin.name));
                            }
                            Err(_) => (),
                        }
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = sender.send(Event::QuickPreview(
                        target,
                        wlx::QuickResult::Internal(Err(io::ErrorKind::Interrupted.into()), None),
                    ));
                    return;
                }
                let result = wlx::read_quick_preview(&target, &cancel);
                let _ = sender.send(Event::QuickPreview(
                    target,
                    wlx::QuickResult::Internal(result, plugin_error),
                ));
            });
        }
    }

    fn show_quick_result(ui: &MainWindow, result: io::Result<preview::Content>) {
        match result {
            Ok(preview::Content::Page(mode, page)) => {
                let mode = if mode == PreviewMode::Hex {
                    "Hex"
                } else {
                    "Text"
                };
                ui.set_quick_note(
                    format!(
                        "{mode} · {} von {} Byte · F3 für die Vollansicht",
                        page.next, page.length
                    )
                    .into(),
                );
                ui.set_quick_text(page.text.into());
            }
            Ok(preview::Content::Image(image)) => {
                ui.set_quick_text("".into());
                ui.set_quick_note("Bild · F3 für die Vollansicht".into());
                ui.set_quick_image(preview::to_slint(&image));
            }
            Ok(preview::Content::Rich(content)) => {
                ui.set_quick_text("".into());
                ui.set_quick_note(
                    format!("{} · F3 für die formatierte Vorschau", content.label()).into(),
                );
            }
            Err(error) => ui.set_quick_text(format!("Vorschau: {error}").into()),
        }
    }

    fn drop_side(&self, window: &slint::Window) -> usize {
        let Some((x, y)) = arco_windows::cursor_screen() else {
            return self.active;
        };
        let Some((left, top, scale)) = window_origin(window) else {
            return self.active;
        };
        self.ui()
            .invoke_panel_at((x - left) as f32 / scale, (y - top) as f32 / scale) as usize
    }

    fn loaded(
        &mut self,
        side: usize,
        id: u64,
        target: Location,
        navigation: Navigation,
        directory: io::Result<Box<LoadedDirectory>>,
    ) {
        let accepts =
            !matches!(navigation, Navigation::Linked) || self.accepts_linked_load(side, id);
        let panel = &mut self.panels[side];
        if panel.request != id {
            return;
        }
        panel.loading = false;
        panel.pending_parent = None;
        if !accepts {
            self.publish(side);
            return;
        }
        let can_fallback = panel.current().deferred.is_none();
        match directory {
            Ok(loaded) => {
                let LoadedDirectory {
                    directory,
                    space,
                    archive,
                    ftp,
                    shell,
                } = *loaded;
                let tab = panel.current_mut();
                let restored = matches!(navigation, Navigation::Refresh) && tab.deferred.is_some();
                let previous = tab.location();
                let follow = previous != target
                    && !matches!(
                        navigation,
                        Navigation::Refresh | Navigation::Linked | Navigation::FtpProfile { .. }
                    );
                let focus = if let Navigation::Focus(path) = &navigation {
                    Some(path.clone())
                } else if previous == target {
                    tab.display_row(tab.cursor).map(|entry| entry.path.clone())
                } else {
                    let mut child = previous.clone();
                    while matches!(navigation, Navigation::Up)
                        && let Some(parent) = child.parent()
                        && parent != target
                    {
                        child = parent;
                    }
                    (child.parent().as_ref() == Some(&target)).then(|| child.row_key())
                };
                if previous != target {
                    match navigation {
                        Navigation::Jump
                        | Navigation::Focus(_)
                        | Navigation::Up
                        | Navigation::Linked
                        | Navigation::FtpProfile { .. } => {
                            tab.back.push(previous);
                            tab.forward.clear();
                        }
                        Navigation::Back => {
                            tab.back.pop();
                            tab.forward.push(previous);
                        }
                        Navigation::Forward => {
                            tab.forward.pop();
                            tab.back.push(previous);
                        }
                        Navigation::Refresh => (),
                    }
                    tab.change_location(&target, archive);
                    tab.manual_view = false;
                } else if tab.deferred.is_some() && matches!(target, Location::Local(_)) {
                    tab.change_location(&target, archive);
                    tab.set_lock(tab.options.lock);
                } else {
                    tab.archive = archive;
                    if let Location::Shell(shell) = &target {
                        tab.shell = Some(shell.clone());
                    }
                }
                tab.ftp = ftp;
                if restored {
                    tab.set_lock(tab.options.lock);
                }
                tab.shell_entries = shell;
                tab.view_scope = None;
                if !tab.manual_view {
                    tab.view_override = view_setup::automatic_view(
                        &self.profile.views,
                        &target,
                        None,
                        &directory.entries,
                    );
                }
                tab.space = space;
                tab.clear_comparison_filter();
                tab.ignore = self.ignore.clone();
                tab.colors = self.file_colors.clone();
                tab.populate_with_focus(
                    directory.entries,
                    self.profile.show_hidden,
                    String::new(),
                    focus.as_deref(),
                );
                self.clear_link_on_scope_change();
                self.restore_pending_navigation_link();
                if !directory.errors.is_empty() {
                    self.status(format!(
                        "{} Einträge konnten nicht gelesen werden.",
                        directory.errors.len()
                    ));
                }
                if let Navigation::FtpProfile {
                    local,
                    opposite_request,
                    link_navigation,
                } = navigation
                    && self.panels[1 - side].request == opposite_request
                {
                    if let Some(local) = local {
                        self.load(1 - side, local, Navigation::Jump);
                    }
                    if link_navigation {
                        self.set_pending_navigation_link(true);
                        self.restore_pending_navigation_link();
                    }
                }
                if follow {
                    self.follow_linked_navigation(side, &target);
                }
            }
            Err(error) => {
                if matches!(navigation, Navigation::Linked)
                    && self.offer_linked_folder(side, id, &target, &error)
                {
                    self.publish(side);
                    return;
                }
                if archive_view::needs_header_password(&error)
                    && side == self.active
                    && self.pending.is_none()
                {
                    self.dialog("input", Pending::ArchiveUnlock(side, target, navigation), Dialog {
                        title: "Verschlüsseltes 7z-Archiv öffnen",
                        description: "Gib das Passwort ein, um die Dateinamen im Archiv anzuzeigen.",
                        placeholder: "Archivpasswort",
                        secret: true,
                        ..Dialog::default()
                    });
                    self.publish(side);
                    return;
                }
                self.status(format!("{}: {error}", target.display()));
                if matches!(navigation, Navigation::Refresh)
                    && can_fallback
                    && error.kind() == io::ErrorKind::NotFound
                    && let Location::Archive { file, folder } = target
                {
                    let fallback = if folder.as_os_str().is_empty() {
                        file.parent()
                            .map(|path| Location::Local(path.to_path_buf()))
                    } else {
                        Some(Location::Archive {
                            file,
                            folder: PathBuf::new(),
                        })
                    };
                    if let Some(fallback) = fallback {
                        self.load_location(side, fallback, Navigation::Refresh);
                    }
                }
            }
        }
        self.publish(side);
    }

    fn completed(&mut self, outcome: Outcome) {
        if self.defer_result_dialog(&outcome) {
            self.deferred_results.push_back(outcome);
            self.ui().set_pending_result_count(self.deferred_results.len().min(i32::MAX as usize) as i32);
            return;
        }
        match outcome {
            Outcome::UtilityReady(task) => self.open_utility(task),
            Outcome::UtilityReport(report) => self.show_utility_report(report),
            Outcome::Properties(sheet) => self.show_properties(*sheet),
            Outcome::MetadataEdited(title, report) => self.finish_metadata_edit(title, report),
            Outcome::SearchReview(review) => self.show_search_review(review),
            Outcome::SearchFeed(review, archive) => self.apply_search_feed(*review, archive),
            Outcome::DuplicateSelection(revision, result) => {
                self.complete_duplicate_selection(revision, result)
            }
            Outcome::FileComment(path, comment) => self.show_comment(path, comment),
            Outcome::PrintPreview(title, body) => self.show_print_preview(title, body),
            Outcome::Release(update) => self.offer_release(update),
            Outcome::Space(map) => self.show_usage_map(map),
            Outcome::GitStatus {
                side,
                request,
                path,
                summary,
                marks,
            } => {
                let panel = &self.panels[side];
                if panel.request == request
                    && panel.current().is_local()
                    && panel.current().path == path
                {
                    panel.current().git_status(marks);
                }
                self.text(
                    "Git-Status",
                    &format!("{}\n\n{summary}", display_path(&path)),
                );
            }
            Outcome::TransferReview(task, text) => self.review_transfer(task, text),
            Outcome::UndoResult(remaining, report) => {
                self.transfers.retain_undo(remaining);
                self.completed(Outcome::Report("Rückgängig".into(), report));
            }
            Outcome::TransferFinished(report) => self.complete_transfer(report),
            Outcome::Notice(message) => {
                self.remember_success(&message);
                self.status(message);
            }
            Outcome::ViewerNotice(message) if self.ui().get_dialog_kind() == "viewer" => {
                self.ui()
                    .set_viewer_notice(crate::locale::message(&message).as_ref().into());
            }
            Outcome::ViewerNotice(message) => self.status(message),
            Outcome::Text(title, body) => self.remember_information(&title, &body),
            Outcome::ClipboardText(body) => self.report(arco_windows::copy_text(&body)),
            Outcome::Entries {
                side,
                location,
                request,
                entries,
                label,
                scope,
            } => {
                if self.panels[side].request == request
                    && self.panels[side].current().location() == location
                {
                    let warnings = if entries.errors.is_empty() {
                        String::new()
                    } else {
                        format!(" · {} Lesefehler", entries.errors.len())
                    };
                    let tab = self.panels[side].current_mut();
                    tab.clear_selected_filter();
                    tab.manual_view = false;
                    tab.view_scope = Some(scope);
                    tab.view_override = view_setup::automatic_view(
                        &self.profile.views,
                        &location,
                        Some(scope),
                        &entries.entries,
                    );
                    tab.populate(
                        entries.entries,
                        self.profile.show_hidden,
                        format!(" · {label}{warnings}"),
                    );
                    self.publish(side);
                    if !entries.errors.is_empty() {
                        self.warning("Lesefehler bei der Suche", &entries.errors.join("\n"));
                    }
                } else {
                    self.status("Ansicht hat sich während der Suche geändert.");
                }
            }
            Outcome::Report(label, report) => {
                let mut summary = format!(
                    "{label} · {} abgeschlossen, {} übersprungen",
                    report.completed, report.skipped
                );
                if report.ignored > 0 {
                    summary.push_str(&format!(
                        " · {} laut Ignorierliste ausgelassen",
                        report.ignored
                    ));
                }
                if report.cancelled {
                    summary.push_str(" · abgebrochen");
                }
                self.status(summary);
                self.remember_result(&label, &report);
            }
            Outcome::RenamePreview(plan) => self.rename_review(plan),
            Outcome::RenameNameList(list, directory) => self.show_rename_names(list, directory),
            Outcome::Renamed(plan) => {
                self.status(format!("{} Einträge umbenannt.", plan.entries().len()));
                self.undo = plan.inverse().ok();
            }
            Outcome::Sync(plan) => self.show_sync(plan),
            Outcome::ComparedPanels {
                roots,
                requests,
                marks,
                hide_equal,
            } => {
                self.show_panel_comparison(&roots, requests, marks, hide_equal);
            }
            Outcome::FolderSizes {
                side,
                request,
                root,
                sizes,
                skipped,
            } => {
                self.show_folder_sizes(side, request, &root, sizes, skipped);
            }
            Outcome::Ftp(view) => self.show_ftp(view),
            #[cfg(windows)]
            Outcome::FtpProxyDetected {
                selection,
                address,
                security,
                result,
            } => {
                self.show_ftp_proxy_offer(selection, address, security, result);
            }
            Outcome::FtpRecycleBin(side, request, location) => {
                if self.panels[side].request == request {
                    self.load_location(side, Location::Ftp(location), Navigation::Jump);
                }
            }
            Outcome::LinkedFolder(request) => self.open_created_linked_folder(*request),
            Outcome::FtpSearch {
                side,
                request,
                location,
                hits,
            } => {
                self.show_ftp_search(side, request, location, hits);
            }
            Outcome::FtpMounted {
                side,
                request,
                location,
                navigation,
                directory,
            } => {
                if self.panels[side].request == request {
                    if !matches!(navigation, Navigation::Refresh) {
                        self.pending_navigation_link = None;
                    }
                    let panel = &mut self.panels[side];
                    if panel.current().options.lock == TabLock::Fixed
                        && !matches!(navigation, Navigation::Refresh)
                        && panel.current().location() != location
                    {
                        panel.tabs.push(Tab::new(panel.current().path.clone()));
                        panel.tab = panel.tabs.len() - 1;
                    }
                    self.next_request += 1;
                    let id = self.next_request;
                    self.panels[side].request = id;
                    self.loaded(side, id, location, navigation, Ok(directory));
                } else {
                    self.status(
                        "FTP-Verbindung nicht übernommen: Das Dateifenster hat sich geändert.",
                    );
                }
            }
            Outcome::PluginsUpdated(index, notice) => {
                self.show_plugin_manager(Some(index));
                if let Some(notice) = notice {
                    self.ui().set_plugin_notice(notice.into());
                }
            }
            Outcome::FtpEditReady(draft, editor) => self.open_downloaded_ftp_draft(*draft, editor),
            Outcome::FtpEditFinished(draft, result, log_error) => {
                self.finish_ftp_upload(*draft, result, log_error)
            }
            Outcome::FtpEditStopped(path, label, report) => {
                self.stop_ftp_upload(&path);
                self.completed(Outcome::Report(label, report));
            }
            Outcome::RemoteLinkLoaded(endpoint, name, target) => {
                self.show_remote_link_target(endpoint, name, target)
            }
            Outcome::RemoteLinkResolved {
                side,
                request,
                location,
                target,
                preview,
            } => self.complete_open_remote_link(side, request, location, *target, preview),
            Outcome::S3Tags(tags) => self.edit_s3_tags(tags),
            Outcome::S3History(history) => self.show_s3_history(history),
            Outcome::S3Versioning(endpoint, bucket, status) => {
                self.show_s3_versioning(endpoint, bucket, status)
            }
            Outcome::Imported(import) => self.show_tc_import(import),
            Outcome::ImportedTabs(name, import) => self.review_tab_import(name, *import),
            Outcome::TabFile(import, replace) => self.apply_tab_file(*import, replace),
            Outcome::ImportedFtp(sites) => self.review_ftp_import(sites),
            Outcome::ImportedNetwork(sites) => self.review_imported_network(sites),
            Outcome::ImportedWorkspaces(workspaces) => self.review_imported_workspaces(workspaces),
            Outcome::ImportedKnownHosts(proposals) => self.review_known_hosts(proposals),
            Outcome::ScheduledNetworkTasks(tasks) => self.review_network_schedule(tasks),
            Outcome::PluginPreview(name, host) => {
                self.status(format!("WLX-Vorschau geöffnet · {name}"));
                self.plugin_previews.push((name, host));
            }
            Outcome::PluginPackage(package) => self.review_plugin_package(*package),
            Outcome::PluginImport(import) => self.review_plugin_import(import),
            Outcome::WdxFields(entry, fields, search) => {
                self.choose_wdx_field(*entry, fields, search)
            }
            Outcome::WfxColumnFields(plugin, name, fields) => {
                self.edit_wfx_columns(*plugin, name, fields)
            }
            Outcome::WdxSorted(entries) => self.apply_wdx_order(entries),
            Outcome::WdxEditable(target, fields) => self.choose_wdx_edit_field(target, fields),
            Outcome::IgnoreImported(rules) => self.edit_ignore_rules(
                &rules,
                Some(
                    "Importierte Liste prüfen und speichern, um die bisherigen Regeln zu ersetzen.",
                ),
            ),
            Outcome::Preview { path, mode, page } => self.show_preview(path, mode, page),
            Outcome::ViewerPage(viewer, page) => {
                if self
                    .viewer
                    .as_ref()
                    .is_some_and(|open| open.path == viewer.path)
                {
                    self.show_viewer_page(viewer, page);
                }
            }
            Outcome::TextCompared(session, index, must_be_open) => {
                if !must_be_open || matches!(self.pending, Some(Pending::TextCompare(_, _))) {
                    self.show_text_comparison(session, index);
                }
            }
            Outcome::ComparisonSaved(error) => self.comparison_saved_without_refresh(&error),
            Outcome::BinaryCompared(session, page, must_be_open) => {
                if !must_be_open || matches!(self.pending, Some(Pending::BinaryCompare(_, _))) {
                    self.show_binary_comparison(session, page);
                }
            }
            Outcome::LocalShares(shares) => self.show_shares(shares),
            Outcome::VolumeLabel(volume) => self.show_volume_label(volume),
            Outcome::Image(path, image) => {
                let ui = self.ui();
                ui.set_dialog_title(display_path(&path).into());
                ui.set_dialog_description(
                    format!("{} × {} px", image.width(), image.height()).into(),
                );
                ui.set_viewer_notice("".into());
                ui.set_dialog_options(strings(std::iter::empty::<&str>()));
                ui.set_viewer_image(preview::to_slint(&image));
                self.preview_image_path = Some(path);
                ui.set_dialog_kind("image".into());
            }
            Outcome::RichPreview(path, content) => self.open_rich_lister(path, content),
            Outcome::StagedPreview(file, content) => self.show_staged_preview(file, content),
        }
    }

    pub fn cancel(&self) {
        if let Some(cancel) = &self.job {
            cancel.store(true, Ordering::Relaxed);
            let ui = self.ui();
            ui.set_job_cancelling(true);
            ui.set_job_status(crate::locale::tr("Abbruch angefordert …").into());
            ui.set_job_progress(-1.0);
        }
    }

    pub fn text(&mut self, title: &str, body: &str) {
        self.enqueue_notice(auxiliary::Notice::info(title, body));
    }

    pub fn new_tab(&mut self) {
        let location = self.current().location();
        let current = self.current().path.clone();
        let panel = &mut self.panels[self.active];
        panel.tabs.push(Tab::new(current));
        let index = panel.tabs.len() - 1;
        panel.tab = index;
        self.load_location(self.active, location, Navigation::Jump);
    }

    pub fn close_tab(&mut self) {
        let panel = &mut self.panels[self.active];
        if panel.tabs.len() <= 1 {
            return;
        }
        let removed = panel.tabs.remove(panel.tab);
        panel.tab = panel.tab.min(panel.tabs.len() - 1);
        panel.loading = false;
        panel.pending_parent = None;
        panel.request = 0;
        self.waiting_loads[self.active] = None;
        if let Some(cancel) = &self.loader_cancel[self.active] {
            cancel.store(true, Ordering::Relaxed);
        }
        self.remember_closed_tab(self.active, removed);
        self.publish(self.active);
        if !self.return_to_tab_base() && (!self.current().loaded || !self.current().is_local()) {
            self.refresh(self.active);
        }
    }
}

pub fn strings<I, S>(values: I) -> ModelRc<SharedString>
where
    I: IntoIterator<Item = S>,
    S: Into<SharedString>,
{
    let list: Vec<_> = values.into_iter().map(Into::into).collect();
    ModelRc::new(VecModel::from(list))
}
