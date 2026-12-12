use super::*;
use crate::DiskTile;

pub(crate) struct UsageMap {
    root: PathBuf,
    total: u64,
    errors: usize,
    rows: Vec<(u64, PathBuf)>,
}
impl UsageMap {
    pub(super) fn scan(root: PathBuf, job: &JobContext) -> io::Result<Self> {
        let mut rows = Vec::new();
        let mut errors = 0;
        let mut last = Instant::now();
        for entry in fs::read_dir(&root)? {
            files::check_cancel(&job.cancel)?;
            let Ok(entry) = entry else {
                errors += 1;
                continue;
            };
            let path = entry.path();
            let usage = files::measure_with(std::slice::from_ref(&path), &job.cancel, |current| {
                if last.elapsed() >= Duration::from_millis(150) {
                    job.progress(display_path(current));
                    last = Instant::now();
                }
            })?;
            errors += usage.errors.len();
            if usage.links == 0 || usage.files + usage.directories > 0 {
                rows.push((usage.bytes, path));
            }
        }
        rows.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let total = rows.iter().fold(0u64, |acc, r| acc.saturating_add(r.0));
        rows.truncate(100);
        Ok(Self {
            root,
            total,
            errors,
            rows,
        })
    }
}

// Divide along the longer screen axis, preserving row order for keyboard selection.
fn layout(rows: &[(u64, PathBuf)], bounds: [f64; 4], tiles: &mut Vec<DiskTile>) {
    let [x, y, w, h] = bounds;
    if rows.is_empty() {
        return;
    }
    if let [(bytes, path)] = rows {
        tiles.push(DiskTile {
            left: x as f32,
            top: y as f32,
            w: w as f32,
            h: h as f32,
            label: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
                .into(),
            amount: human_size(*bytes).into(),
        });
        return;
    }
    let sum = rows.iter().map(|r| r.0 as f64).sum::<f64>();
    if sum == 0. {
        return;
    }
    let mut pivot = 0;
    let mut size = 0.;
    while pivot < rows.len() - 1 && size < sum / 2. {
        size += rows[pivot].0 as f64;
        pivot += 1;
    }
    let fraction = size / sum;
    let (a, b) = if w * 4. > h {
        (
            [x, y, w * fraction, h],
            [x + w * fraction, y, w * (1. - fraction), h],
        )
    } else {
        (
            [x, y, w, h * fraction],
            [x, y + h * fraction, w, h * (1. - fraction)],
        )
    };
    layout(&rows[..pivot], a, tiles);
    layout(&rows[pivot..], b, tiles);
}

impl App {
    pub(in crate::app) fn show_usage_map(&mut self, map: UsageMap) {
        let summary = format!(
            "{} · {} · {} Lesefehler",
            display_path(&map.root),
            human_size(map.total),
            map.errors
        );
        if map.rows.is_empty() {
            self.text("Speicherbelegung", &summary);
            return;
        }
        let mut tiles = Vec::new();
        let count = map.rows.iter().take_while(|r| r.0 > 0).count();
        layout(&map.rows[..count], [0., 0., 1., 1.], &mut tiles);
        let mut text = String::from(
            "Logische Größe · Flächen zeigen die größten 100 Einträge ohne Verknüpfungen\n",
        );
        let mut labels = Vec::new();
        for (size, path) in &map.rows {
            let label = format!(
                "{} · {} · {:.1} %",
                path.file_name().unwrap_or_default().to_string_lossy(),
                human_size(*size),
                *size as f64 * 100. / map.total.max(1) as f64
            );
            let _ = writeln!(text, "{label}");
            labels.push(label);
        }
        let paths = map.rows.into_iter().map(|r| r.1).collect();
        let options: Vec<_> = labels.iter().map(String::as_str).collect();
        self.dialog(
            "review",
            Pending::Product(Action::Inspect(paths)),
            Dialog {
                title: "Speicherbelegung",
                description: &summary,
                value: &text,
                options: &options,
                options_label: "Ordner öffnen oder Datei im Lister ansehen",
                confirm_label: "Ansehen",
                ..Default::default()
            },
        );
        let ui = self.ui();
        let mut data = ui.get_message_data();
        data.tiles = slint::ModelRc::new(slint::VecModel::from(tiles));
        data.expanded = false;
        ui.set_message_data(data);
    }
}

#[test]
fn proportional_tiles_match_keyboard_order_and_cover_the_map() {
    let mut tiles = Vec::new();
    let rows = [
        (60, "a".into()),
        (25, "b".into()),
        (10, "c".into()),
        (5, "d".into()),
    ];
    layout(&rows, [0., 0., 1., 1.], &mut tiles);
    assert_eq!(tiles.len(), rows.len());
    for (tile, (size, name)) in tiles.iter().zip(rows) {
        assert_eq!(tile.label.as_str(), name.to_str().unwrap());
        assert!((tile.w * tile.h - size as f32 / 100.).abs() < 1e-5);
        assert!(tile.left + tile.w <= 1.00001 && tile.top + tile.h <= 1.00001);
    }
}
