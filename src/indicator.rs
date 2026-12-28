//! All work is driven by turn boundaries. No frame timer and no polling.
use crate::meter::Shared;
use objc2::{MainThreadOnly, rc::Retained};
use objc2_app_kit::{
    NSBackingStoreType, NSBox, NSBoxType, NSCellImagePosition, NSColor, NSEvent, NSFont, NSPanel,
    NSPopUpMenuWindowLevel, NSScreen, NSStatusItem, NSTextField, NSTitlePosition,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
thread_local! {static INDICATOR:RefCell<Option<Indicator>>=const{RefCell::new(None)};}
struct Indicator {
    status: Retained<NSStatusItem>,
    mode: String,
    window: Option<Island>,
    scheduled: Option<std::time::Instant>,
}
pub const MODES: [(&str, &str); 3] = [
    ("off", "Solo barra dei menu"),
    ("notch", "Dynamic Island"),
    ("desktop", "Angolo del desktop"),
];
pub fn mode(dir: &Path) -> String {
    let value = crate::catalog::read(&dir.join("rust-indicator.json")).unwrap_or_default();
    MODES
        .iter()
        .find(|(k, _)| value["mode"] == *k)
        .map_or("notch", |v| v.0)
        .into()
}
struct Island {
    background: Retained<NSBox>,
    panel: Retained<NSPanel>,
    quota: Retained<NSTextField>,
    dot: Retained<NSBox>,
}
fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}
const DOT: f64 = 8.;
fn frame(
    display: NSRect,
    desktop: Option<NSRect>,
    height: f64,
    edges: Option<(f64, f64)>,
) -> NSRect {
    if let Some(f) = desktop {
        return rect(
            f.origin.x + f.size.width - 86.,
            f.origin.y + f.size.height - 40.,
            72.,
            28.,
        );
    }
    let width = edges.map_or(80., |(l, r)| r - l + 116.);
    rect(
        display.origin.x + (display.size.width - width) / 2.,
        display.origin.y + display.size.height - height,
        width,
        height,
    )
}
fn positions(panel: NSRect, edges: Option<(f64, f64)>) -> (NSRect, NSRect) {
    let mid = panel.size.width / 2.;
    let (l, r) = edges.map_or((mid - 24., mid - 9.), |(l, r)| {
        (l - panel.origin.x - 16., r - panel.origin.x + 8.)
    });
    let y = panel.size.height / 2.;
    (
        rect(l.round(), y - 4., DOT, DOT),
        rect(r.round(), y - 9., 43., 18.),
    )
}
fn quota_text(value: Option<u64>) -> String {
    value
        .filter(|v| *v <= 100)
        .map(|v| format!("{v}%"))
        .unwrap_or_else(|| "—".to_string())
}
fn display(mtm: MainThreadMarker) -> Option<Retained<NSScreen>> {
    let pointer = NSEvent::mouseLocation();
    let screens = NSScreen::screens(mtm);
    (0..screens.count())
        .map(|i| screens.objectAtIndex(i))
        .find(|s| {
            let f = s.frame();
            pointer.x >= f.origin.x
                && pointer.x < f.origin.x + f.size.width
                && pointer.y >= f.origin.y
                && pointer.y < f.origin.y + f.size.height
        })
        .or_else(|| NSScreen::mainScreen(mtm))
}
fn make_window(mtm: MainThreadMarker) -> Island {
    let bounds = rect(0., 0., 320., 32.);
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        bounds,
        NSWindowStyleMask::Borderless
            | NSWindowStyleMask::NonactivatingPanel
            | NSWindowStyleMask::FullSizeContentView,
        NSBackingStoreType::Buffered,
        false,
    );
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setHidesOnDeactivate(false);
    panel.setIgnoresMouseEvents(true);
    panel.setMovable(false);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setLevel(NSPopUpMenuWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    panel.setHasShadow(false);
    let dot = NSBox::initWithFrame(NSBox::alloc(mtm), positions(bounds, None).0);
    dot.setBoxType(NSBoxType::Custom);
    dot.setTitlePosition(NSTitlePosition::NoTitle);
    dot.setBorderWidth(0.);
    dot.setCornerRadius(DOT / 2.);
    dot.setFillColor(&NSColor::systemGreenColor());
    let view = panel.contentView().unwrap();
    let quota = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    quota.setMaximumNumberOfLines(1);
    quota.setDrawsBackground(false);
    quota.setTextColor(Some(&NSColor::whiteColor()));
    quota.setFont(Some(&NSFont::boldSystemFontOfSize(13.)));
    let background = NSBox::initWithFrame(NSBox::alloc(mtm), bounds);
    background.setBoxType(NSBoxType::Custom);
    background.setTitlePosition(NSTitlePosition::NoTitle);
    background.setBorderWidth(0.);
    background.setFillColor(&NSColor::blackColor());
    view.addSubview(&background);
    view.addSubview(&dot);
    view.addSubview(&quota);
    Island {
        panel,
        dot,
        quota,
        background,
    }
}
impl Island {
    fn show(&self, s: &NSScreen, desktop: bool, error: bool, left: Option<u64>) {
        let edges = if !desktop && s.safeAreaInsets().top > 0. {
            let l = s.auxiliaryTopLeftArea();
            let r = s.auxiliaryTopRightArea();
            (l.size.width > 0. && r.size.width > 0.)
                .then_some((l.origin.x + l.size.width, r.origin.x))
        } else {
            None
        };
        let safe = s.safeAreaInsets().top;
        let f = s.frame();
        let visible = s.visibleFrame();
        let height = if safe > 0. {
            safe
        } else {
            (f.origin.y + f.size.height - visible.origin.y - visible.size.height).clamp(22., 32.)
        };
        let panel = frame(f, desktop.then_some(visible), height, edges);
        self.panel.setFrame_display(panel, false);
        let radius = (panel.size.height * 0.34).min(13.);
        self.background.setCornerRadius(radius);
        self.background.setFrame(rect(
            0.,
            0.,
            panel.size.width,
            panel.size.height + if desktop { 0. } else { radius },
        ));
        let (dot, quota) = positions(panel, edges);
        let color = if error {
            NSColor::systemRedColor()
        } else {
            NSColor::systemGreenColor()
        };
        self.dot.setFillColor(&color);
        self.dot.setFrame(dot);
        self.quota.setFrame(quota);
        self.quota
            .setStringValue(&NSString::from_str(&quota_text(left)));

        self.panel.orderFrontRegardless();
    }
}
pub fn short_name(model: &str) -> String {
    let name = model.rsplit('/').next().unwrap_or(model);
    let name = if let Some(gpt) = name.strip_prefix("gpt-") {
        gpt.split_once('-').map_or_else(
            || format!("GPT-{gpt}"),
            |(version, family)| {
                let mut chars = family.chars();
                format!(
                    "GPT-{version} {}{}",
                    chars
                        .next()
                        .map(|c| c.to_ascii_uppercase())
                        .unwrap_or_default(),
                    chars.as_str()
                )
            },
        )
    } else {
        name.to_string()
    };
    if name.chars().count() > 23 {
        format!("{}…", name.chars().take(22).collect::<String>())
    } else {
        name
    }
}
pub fn set_mark(status: &NSStatusItem, mtm: MainThreadMarker, provider: &str, model: &str) {
    if let Some(b) = status.button(mtm) {
        b.setTitle(&NSString::from_str(""));
        b.setImagePosition(NSCellImagePosition::ImageOnly);
        b.setImage(crate::icons::image(provider).as_deref());
        let tip = if model.is_empty() {
            "Codex Switch".into()
        } else {
            format!("Codex Switch · {}", short_name(model))
        };
        b.setToolTip(Some(&NSString::from_str(&tip)));
    }
}
fn refresh(activity: &Shared) {
    let mtm = MainThreadMarker::new().unwrap();
    let (active, model, provider, remaining, failure) = {
        let a = activity.lock().unwrap();
        let turn = a.active.values().next_back().unwrap_or(&a.last);
        (
            !a.active.is_empty(),
            turn["model"].as_str().unwrap_or_default().to_owned(),
            turn["provider"].as_str().unwrap_or("openai").to_owned(),
            crate::quota::display(turn),
            a.failure_deadline(),
        )
    };
    INDICATOR.with_borrow_mut(|current| {
        let Some(ui) = current else { return };
        set_mark(&ui.status, mtm, &provider, &model);
        if ui.scheduled != failure {
            ui.scheduled = failure;
            if let Some(deadline) = failure {
                let weak = Arc::downgrade(activity);
                let delay = deadline.saturating_duration_since(std::time::Instant::now())
                    + std::time::Duration::from_millis(10);
                if let Ok(when) = dispatch2::DispatchTime::try_from(delay) {
                    let _ = dispatch2::DispatchQueue::main().after(when, move || {
                        if let Some(a) = weak.upgrade() {
                            refresh(&a)
                        }
                    });
                }
            }
        }
        if (!active && failure.is_none()) || ui.mode == "off" {
            if let Some(w) = &ui.window {
                w.panel.orderOut(None)
            }
            return;
        }
        let Some(screen) = display(mtm) else { return };
        let island = ui.window.get_or_insert_with(|| make_window(mtm));
        island.show(&screen, ui.mode == "desktop", failure.is_some(), remaining);
    })
}
pub fn install(status: Retained<NSStatusItem>, mode: String, activity: &Shared) {
    INDICATOR.with_borrow_mut(|current| {
        *current = Some(Indicator {
            status,
            mode,
            window: None,
            scheduled: None,
        })
    });
    let weak = Arc::downgrade(activity);
    activity.lock().unwrap().notify = Some(Box::new(move || {
        let weak = weak.clone();
        dispatch2::DispatchQueue::main().exec_async(move || {
            if let Some(shared) = weak.upgrade() {
                refresh(&shared)
            }
        })
    }));
    refresh(activity)
}
pub fn select(dir: &Path, index: usize, activity: &Shared) -> anyhow::Result<()> {
    let Some((name, _)) = MODES.get(index) else {
        anyhow::bail!("invalid mode")
    };
    crate::settings::atomic(
        dir,
        "rust-indicator.json",
        &serde_json::json!({"version":1,"mode":name}),
    )?;
    INDICATOR.with_borrow_mut(|current| {
        if let Some(ui) = current {
            ui.mode = (*name).into()
        }
    });
    refresh(activity);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notch_height_island_positions_dot_and_usage_on_opposite_sides() {
        for screen in [
            rect(0., 0., 1512., 982.),
            rect(-1920., -180., 1920., 1080.),
            rect(20., 900., 1440., 900.),
        ] {
            let center = screen.origin.x + screen.size.width / 2.;

            let edges = (center - 90., center + 90.);
            let island = frame(screen, None, 32., Some(edges));
            for h in [24., 32., 37., 38.] {
                let b = frame(screen, None, h, Some(edges));
                assert_eq!(b.size.height, h);
                assert_eq!(b.origin.y + h, screen.origin.y + screen.size.height);
                assert_eq!(b.origin.x + b.size.width / 2., center);
            }
            let (dot, quota) = positions(island, Some(edges));
            assert_eq!(island.origin.x + dot.origin.x + DOT, edges.0 - 8.);
            assert_eq!(island.origin.x + quota.origin.x, edges.1 + 8.);
            assert_eq!(
                dot.origin.y + DOT / 2.,
                quota.origin.y + quota.size.height / 2.
            );
        }
        assert_eq!(quota_text(Some(0)), "0%");
        assert_eq!(quota_text(Some(79)), "79%");
        assert_eq!(quota_text(None), "—");
    }
    #[test]
    fn error_is_temporary_and_success_clears_it() {
        let a = Shared::default();
        let dir = tempfile::tempdir().unwrap();
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let finish = |code| {
            let mut t = crate::meter::Turn::new(
                a.clone(),
                "test",
                "mock",
                dir.path().join("rows"),
                Arc::new(sem.clone().try_acquire_owned().unwrap()),
            );
            t.set_status(code);
        };
        finish(0);
        assert!(a.lock().unwrap().failure_deadline().is_none());
        finish(502);
        assert!(a.lock().unwrap().failure_deadline().is_some());
        finish(200);
        assert!(a.lock().unwrap().failure_deadline().is_none());
        a.lock().unwrap().failed =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(9));
        assert!(a.lock().unwrap().failure_deadline().is_none());
    }
    #[test]
    fn concurrent_requests_keep_the_same_indicator_until_the_last_finishes() {
        use crate::meter::Turn;
        let activity = Shared::default();
        let d = tempfile::tempdir().unwrap();
        let permits = Arc::new(tokio::sync::Semaphore::new(2));
        let begin = || {
            Turn::new(
                activity.clone(),
                "test",
                "mock",
                d.path().join("test.jsonl"),
                Arc::new(permits.clone().try_acquire_owned().unwrap()),
            )
        };
        let visible = || !activity.lock().unwrap().active.is_empty();
        assert!(!visible());
        let a = begin();
        assert!(visible());
        let b = begin();
        assert!(visible());
        drop(a);
        assert!(visible());
        drop(b);
        assert!(!visible());
    }
}
