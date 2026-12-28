use crate::{bridge::text, meter, server::App};
use objc2::{MainThreadOnly, rc::Retained, runtime::AnyObject, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSBox, NSBoxType, NSButton, NSColor, NSFont, NSScrollView, NSSearchField,
    NSSegmentedControl, NSTextField, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;

struct RowAction {
    id: String,
    on: bool,
    kind: i32,
}
pub struct Panel {
    actions: RefCell<Vec<RowAction>>,
    options: Vec<Retained<NSButton>>,
    preview: bool,
    window: Retained<NSWindow>,
    tabs: Retained<NSSegmentedControl>,
    search: Retained<NSSearchField>,
    list: Retained<NSScrollView>,
    subtitle: Retained<NSTextField>,
}
fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}
fn label(parent: &NSView, s: &str, frame: NSRect, large: bool) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(s), parent.mtm());
    field.setFrame(frame);
    let font = if large {
        NSFont::boldSystemFontOfSize(13.)
    } else {
        NSFont::systemFontOfSize(12.)
    };
    field.setFont(Some(&font));
    if !large {
        field.setTextColor(Some(&NSColor::secondaryLabelColor()))
    }
    field.setSelectable(true);
    parent.addSubview(&field);
    field
}
impl Panel {
    pub fn new(mtm: MainThreadMarker, target: &AnyObject, preview: bool) -> Self {
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0., 0., 690., 506.),
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // The delegate owns the window and can reopen it after a close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(if preview {
            "Codex Switch · Anteprima"
        } else {
            "Codex Switch"
        }));
        window.center();
        let view = window.contentView().unwrap();
        let tabs = NSSegmentedControl::initWithFrame(
            NSSegmentedControl::alloc(mtm),
            rect(10., 454., 467., 32.),
        );
        tabs.setSegmentCount(5);
        for (i, s) in ["Attività", "Modelli", "Provider", "Impostazioni", "Account"]
            .iter()
            .enumerate()
        {
            tabs.setLabel_forSegment(&NSString::from_str(s), i as isize);
            tabs.setWidth_forSegment(if i == 3 { 99. } else { 74. }, i as isize);
        }
        tabs.setSelectedSegment(0);
        let search =
            NSSearchField::initWithFrame(NSSearchField::alloc(mtm), rect(478., 457., 116., 26.));
        search.setPlaceholderString(Some(&NSString::from_str("Cerca")));
        search.setSendsSearchStringImmediately(true);
        // Each action is implemented by MenuDelegate, retained by the application loop.
        let refresh = unsafe {
            tabs.setTarget(Some(target));
            tabs.setAction(Some(sel!(refresh:)));
            search.setTarget(Some(target));
            search.setAction(Some(sel!(refresh:)));
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Aggiorna"),
                Some(target),
                Some(sel!(refresh:)),
                mtm,
            )
        };
        refresh.setFrame(rect(596., 453., 84., 32.));
        view.addSubview(&tabs);
        view.addSubview(&search);
        view.addSubview(&refresh);
        let subtitle = label(&view, "", rect(23., 420., 648., 23.), false);
        let list = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0., 0., 690., 412.));
        list.setHasVerticalScroller(true);
        list.setDrawsBackground(true);
        view.addSubview(&list);
        let options = crate::settings::OPTIONS
            .iter()
            .enumerate()
            .map(|(i, (_, name, _))| {
                let b = unsafe {
                    NSButton::checkboxWithTitle_target_action(
                        &NSString::from_str(name),
                        Some(target),
                        Some(sel!(changeSetting:)),
                        mtm,
                    )
                };
                b.setEnabled(!preview);
                b.setTag(i as isize);
                b
            })
            .collect();
        Self {
            actions: RefCell::new(Vec::new()),
            options,
            preview,
            window,
            tabs,
            search,
            list,
            subtitle,
        }
    }
    #[cfg(debug_assertions)]
    pub fn verify(&self, app: &App, dir: &std::path::Path) {
        let view = self.window.contentView().unwrap();
        for index in 0..5 {
            self.tabs.setSelectedSegment(index);
            self.reload(app);
            let pdf = view.dataWithPDFInsideRect(view.bounds());
            std::fs::write(dir.join(format!("view-{index}.pdf")), pdf.to_vec()).unwrap();
        }
        self.tabs.setSelectedSegment(1);
        self.search
            .setStringValue(&NSString::from_str("nonexistent-model-34343"));
        self.reload(app);
        assert!(self.subtitle.stringValue().to_string().ends_with(" 0"));
    }
    pub fn toggle(&self, app: &App, b: &NSButton) {
        if self.preview {
            return;
        }
        let result = {
            let actions = self.actions.borrow();
            let Some(action) = actions.get(b.tag() as usize) else {
                return;
            };
            let Ok(c) = app.cat.current() else { return };
            match action.kind {
                1 => c.set_model(&action.id, !action.on),
                2 => c.set_provider(&action.id, !action.on),
                4 => crate::accounts::change(
                    &c.dir,
                    if action.on { "pause" } else { "resume" },
                    &action.id,
                ),
                _ => return,
            }
        };
        self.reload(app);
        if result.is_err() {
            self.subtitle.setStringValue(&NSString::from_str(
                "Modifica non riuscita. Controlla il provider e le impostazioni del profilo.",
            ));
        }
    }
    pub fn change(&self, app: &App, b: &NSButton) {
        if self.preview {
            return;
        }
        if let Some((id, _, _)) = crate::settings::OPTIONS.get(b.tag() as usize) {
            let failed = id.set(&app.cat.dir, b.state() == 1).is_err();
            self.reload(app);
            if failed {
                self.subtitle.setStringValue(&NSString::from_str(
                    "Impossibile salvare. Le impostazioni precedenti sono rimaste invariate.",
                ));
            }
        }
    }
    pub fn show(&self, app: &App) {
        self.reload(app);
        self.window.makeKeyAndOrderFront(None)
    }
    pub fn reload(&self, app: &App) {
        let mtm = self.window.mtm();
        let settings = self.tabs.selectedSegment() == 3;
        self.search.setHidden(settings);
        if settings {
            self.subtitle
                .setStringValue(&NSString::from_str(if self.preview {
                    "Anteprima in sola lettura"
                } else {
                    "Le modifiche valgono dalle prossime richieste."
                }));
            let doc = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., 668., 412.));
            for (i, (key, _, detail)) in crate::settings::OPTIONS.iter().enumerate() {
                let y = 360. - (i as f64) * 86.;
                let b = &self.options[i];
                b.setFrame(rect(24., y, 620., 26.));
                b.setState(key.enabled(&app.cat.dir) as isize);
                doc.addSubview(b);
                label(&doc, detail, rect(44., y - 36., 600., 36.), false);
            }
            self.list.setDocumentView(Some(&doc));
            return;
        }
        let Ok(cat) = app.cat.current() else {
            self.subtitle
                .setStringValue(&NSString::from_str("Catalogo non disponibile"));
            return;
        };
        let query = self.search.stringValue().to_string().to_lowercase();
        let mut rows: Vec<(String, String, String, Option<RowAction>)> = vec![];
        self.actions.borrow_mut().clear();
        let caption = match self.tabs.selectedSegment() {
            1 => {
                for item in cat.inventory() {
                    let id = text(&item["id"]);
                    let on = item["visible"] == true;
                    if item["available"] != true && !on {
                        continue;
                    }
                    let title = text(&item["name"]);
                    rows.push((
                        if title.is_empty() {
                            id.to_string()
                        } else {
                            title.to_owned()
                        },
                        cat.owner(id),
                        if on { "Visibile" } else { "Nascosto" }.into(),
                        Some(RowAction {
                            id: id.into(),
                            on,
                            kind: 1,
                        }),
                    ));
                }
                for m in &cat.listed {
                    let id = text(&m["id"]);
                    if !id.contains('/') {
                        rows.push((cat.name(id), "ChatGPT".into(), "Integrato".into(), None));
                    }
                }
                rows.sort_by_key(|r| r.0.to_lowercase());
                format!("{} modelli disponibili", rows.len())
            }
            2 => {
                for item in cat.providers() {
                    let on = item["enabled"] == true;
                    let id = text(&item["id"]);
                    let n = item["models"].as_u64().unwrap_or_default();
                    let desc = match n {
                        0 => "Catalogo da configurare".into(),
                        1 => "1 modello".into(),
                        _ => format!("{n} modelli"),
                    };
                    rows.push((
                        text(&item["name"]).to_string(),
                        desc,
                        if on { "Attivo" } else { "Disattivato" }.into(),
                        Some(RowAction {
                            id: id.into(),
                            on,
                            kind: 2,
                        }),
                    ));
                }
                rows.sort_by_key(|r| r.2 != "Attivo");
                format!("{} provider abilitati", cat.enabled.len())
            }
            4 => {
                let Ok(status) = crate::accounts::snapshot(&cat.dir) else {
                    self.subtitle
                        .setStringValue(&NSString::from_str("Account non disponibili"));
                    return;
                };
                for item in status["accounts"].as_array().into_iter().flatten() {
                    let on = item["paused"] != true;
                    let mut detail = if item["selected"] == true {
                        "Selezionato".to_string()
                    } else {
                        "ChatGPT".to_string()
                    };
                    if let Some(q) = app
                        .activity
                        .lock()
                        .unwrap()
                        .account_quota(text(&item["id"]))
                        .or_else(|| item["remaining"].as_u64())
                    {
                        detail.push_str(&format!("  ·  {q}% disponibile"))
                    }
                    rows.push((
                        text(&item["label"]).into(),
                        detail,
                        if on { "Attivo" } else { "In pausa" }.into(),
                        Some(RowAction {
                            id: text(&item["id"]).into(),
                            on,
                            kind: 4,
                        }),
                    ));
                }
                format!("{} account ChatGPT", rows.len())
            }
            _ => {
                let active = app.activity.lock().unwrap().active_rows();
                for turn in &active {
                    let phase = match text(&turn["phase"]) {
                        "upload" => "Invio o attesa del servizio",
                        "streaming" => "Risposta in corso",
                        "receiving" => "Ricezione",
                        _ => "Preparazione",
                    };
                    let detail = if let Some(tag) = turn["threadTag"].as_str() {
                        format!("{phase}  ·  Chat {tag}")
                    } else {
                        phase.to_owned()
                    };
                    let status = if turn["stalled"] == true {
                        format!("Attesa · {} s", turn["quietSeconds"])
                    } else {
                        "In corso".to_owned()
                    };
                    rows.push((cat.name(text(&turn["model"])), detail, status, None));
                }
                let events = meter::recent(&app.cat.dir.join("usage-events.jsonl"));
                for e in events {
                    let title = cat.name(text(&e["model"]));
                    let status = match e["status"].as_u64() {
                        Some(200..=299) => "Completata",
                        Some(0) => "Annullata",
                        Some(400..) => "Errore",
                        _ => "—",
                    };
                    let time = chrono::DateTime::parse_from_rfc3339(text(&e["at"]))
                        .ok()
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("%d/%m  %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default();
                    let tokens = e["totalTokens"]
                        .as_u64()
                        .map(|t| format!("  ·  {t} token"))
                        .unwrap_or_default();
                    rows.push((title, format!("{time}{tokens}"), status.into(), None));
                }
                format!(
                    "{} in corso  ·  {} recenti",
                    active.len(),
                    rows.len() - active.len()
                )
            }
        };
        rows.retain(|(title, detail, _, _)| {
            query.is_empty()
                || title.to_lowercase().contains(&query)
                || detail.to_lowercase().contains(&query)
        });
        self.subtitle
            .setStringValue(&NSString::from_str(&if query.is_empty() {
                caption
            } else {
                format!("Risultati trovati · {}", rows.len())
            }));
        let height = (rows.len() as f64 * 48. + 12.).max(412.);
        let doc = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., 668., height));
        if rows.is_empty() {
            label(
                &doc,
                "Nessun risultato",
                rect(25., height - 46., 400., 24.),
                true,
            );
        }
        for (idx, (title, detail, right, action)) in rows.into_iter().enumerate() {
            let y = height - 48. * (idx + 1) as f64;
            label(&doc, &title, rect(22., y + 18., 500., 19.), true);
            label(&doc, &detail, rect(22., y + 1., 500., 18.), false);
            if let Some(action) = action.filter(|_| !self.preview) {
                let target = self.tabs.target();
                let button = unsafe {
                    NSButton::checkboxWithTitle_target_action(
                        &NSString::from_str(&right),
                        target.as_deref(),
                        Some(sel!(toggleRow:)),
                        mtm,
                    )
                };
                button.setFrame(rect(530., y + 10., 133., 23.));
                button.setState(action.on as isize);
                let mut actions = self.actions.borrow_mut();
                button.setTag(actions.len() as isize);
                actions.push(action);
                doc.addSubview(&button);
            } else {
                label(&doc, &right, rect(530., y + 10., 133., 20.), false);
            }
            let line = NSBox::initWithFrame(NSBox::alloc(mtm), rect(22., y - 6., 635., 1.));
            line.setBoxType(NSBoxType::Separator);
            doc.addSubview(&line);
        }
        self.list.setDocumentView(Some(&doc));
        doc.scrollPoint(NSPoint::new(0., height - 412.));
    }
}
