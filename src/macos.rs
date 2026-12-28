//! AppKit stays on the main thread. All menu data is loaded on demand.
use crate::server::App;
use objc2::{
    DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::ProtocolObject,
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSColor, NSFont, NSImage,
    NSImageView, NSLineBreakMode, NSMenu, NSMenuDelegate, NSMenuItem, NSProgressIndicator,
    NSStatusBar, NSTextAlignment, NSTextField, NSView,
};
use objc2_foundation::{
    MainThreadMarker, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};
use std::cell::OnceCell;
use std::sync::{Arc, Mutex};

fn row(menu: &NSMenu, label: &str) -> Retained<NSMenuItem> {
    let item = NSMenuItem::new(menu.mtm());
    item.setTitle(&NSString::from_str(label));
    item.setEnabled(false);
    menu.addItem(&item);
    item
}
fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}
fn label(view: &NSView, value: &str, frame: NSRect, bold: bool, right: bool) {
    let f = NSTextField::labelWithString(&NSString::from_str(value), view.mtm());
    f.setFrame(frame);
    f.setMaximumNumberOfLines(1);
    f.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    let font = if bold {
        NSFont::boldSystemFontOfSize(13.)
    } else {
        NSFont::systemFontOfSize(12.)
    };
    f.setFont(Some(&font));
    if !bold {
        f.setTextColor(Some(&NSColor::secondaryLabelColor()));
    }
    if right {
        f.setAlignment(NSTextAlignment::Right);
    }
    view.addSubview(&f);
}
fn symbol(item: &NSMenuItem, name: &str) {
    item.setImage(
        NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(name),
            None,
        )
        .as_deref(),
    )
}
fn summary(
    menu: &NSMenu,
    provider: &str,
    title: &str,
    left: Option<u64>,
    data: Option<&crate::tray_usage::Summary>,
) {
    let mtm = menu.mtm();
    let height = if left.is_some() { 87. } else { 66. };
    let v = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., 299., height));
    if let Some(img) = crate::icons::image(provider) {
        let icon = NSImageView::imageViewWithImage(&img, mtm);
        icon.setFrame(rect(15., height - 28., 17., 17.));
        v.addSubview(&icon);
    }
    label(
        &v,
        title,
        rect(
            39.,
            height - 29.,
            if left.is_some() { 137. } else { 238. },
            19.,
        ),
        true,
        false,
    );
    if let Some(n) = left {
        label(
            &v,
            &format!("{n}% residuo"),
            rect(177., height - 28., 105., 18.),
            false,
            true,
        );
        let bar = NSProgressIndicator::initWithFrame(
            NSProgressIndicator::alloc(mtm),
            rect(16., height - 49., 266., 13.),
        );
        bar.setIndeterminate(false);
        bar.setMinValue(0.);
        bar.setMaxValue(100.);
        bar.setDoubleValue(n as f64);
        v.addSubview(&bar);
    }
    label(&v, "Oggi", rect(15., 8., 52., 19.), false, false);
    let line = data
        .map(|s| s.today.line())
        .unwrap_or_else(|| "Calcolo in corso…".into());
    label(&v, &line, rect(63., 8., 219., 19.), false, true);
    let item = row(menu, &format!("{title} · {line}"));
    item.setView(Some(&v));
}
fn usage_menu(menu: &NSMenu, s: &crate::tray_usage::Summary) {
    let mtm = menu.mtm();
    let parent = row(menu, "Utilizzo");
    parent.setEnabled(true);
    symbol(&parent, "chart.bar");
    let sub = NSMenu::new(mtm);
    sub.setAutoenablesItems(false);
    let h = if s.models.is_empty() {
        80.
    } else {
        118. + s.models.len() as f64 * 24.
    };
    let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., 310., h));
    for (idx, (period, total)) in [("7 giorni", s.week), ("30 giorni", s.month)]
        .into_iter()
        .enumerate()
    {
        let y = h - 31. - idx as f64 * 28.;
        label(&view, period, rect(14., y, 75., 18.), true, false);
        label(&view, &total.line(), rect(87., y, 208., 18.), false, true);
    }
    if !s.models.is_empty() {
        label(
            &view,
            "Più usati negli ultimi 7 giorni",
            rect(14., h - 96., 280., 18.),
            true,
            false,
        );
        for (i, (model, total)) in s.models.iter().enumerate() {
            let y = h - 121. - i as f64 * 24.;
            label(
                &view,
                &crate::indicator::short_name(model),
                rect(14., y, 178., 18.),
                false,
                false,
            );
            let unit = if total.requests == 1 {
                "richiesta"
            } else {
                "richieste"
            };
            label(
                &view,
                &format!("{} {unit}", crate::tray_usage::compact(total.requests)),
                rect(192., y, 103., 18.),
                false,
                true,
            );
        }
    }
    let item = row(&sub, "Riepilogo utilizzo");
    item.setView(Some(&view));
    parent.setSubmenu(Some(&sub))
}
#[derive(Default)]
struct Balances {
    busy: bool,
    values: serde_json::Value,
    at: Option<String>,
}
fn provider_menu(
    menu: &NSMenu,
    delegate: &MenuDelegate,
    usage: Option<&crate::tray_usage::Summary>,
    native: Option<u64>,
) {
    let state = delegate.ivars();
    let Ok(cat) = state.app.cat.current() else {
        return;
    };
    let parent = row(menu, "Provider");
    symbol(&parent, "square.grid.2x2");
    parent.setEnabled(true);
    let mtm = menu.mtm();
    let sub = NSMenu::new(mtm);
    sub.setAutoenablesItems(false);
    let mut rows = vec![("openai".to_string(), "ChatGPT".to_string())];
    for v in cat.providers().into_iter().filter(|v| v["enabled"] == true) {
        rows.push((
            crate::bridge::text(&v["id"]).to_owned(),
            crate::bridge::text(&v["name"]).to_owned(),
        ))
    }
    let balances = state.balances.lock().unwrap();
    for (id, name) in rows {
        let mut total = crate::tray_usage::Total::default();
        if let Some(s) = usage {
            for (k, v) in &s.providers {
                if cat.family(k) == id {
                    total.add(*v)
                }
            }
        }
        let value = if id == "openai" {
            native.map(|n| format!("{n}% residuo"))
        } else {
            balances.values[&id].as_str().map(str::to_owned)
        };
        let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., 352., 44.));
        if let Some(img) = crate::icons::image(&id) {
            let mark = NSImageView::imageViewWithImage(&img, mtm);
            mark.setFrame(rect(14., 14., 17., 17.));
            view.addSubview(&mark);
        }
        label(
            &view,
            &name,
            rect(39., 22., if value.is_some() { 154. } else { 294. }, 18.),
            true,
            false,
        );
        if let Some(v) = value {
            label(&view, &v, rect(192., 22., 146., 18.), false, true)
        }
        let detail = if usage.is_some() {
            format!("Oggi · {}", total.line())
        } else {
            "Calcolo…".into()
        };
        label(&view, &detail, rect(39., 3., 300., 18.), false, false);
        row(&sub, &name).setView(Some(&view));
    }
    if !state.preview {
        sub.addItem(&NSMenuItem::separatorItem(mtm));
        let title = if balances.busy {
            "Aggiornamento…".into()
        } else if let Some(at) = &balances.at {
            format!("Aggiorna saldi · {at}")
        } else {
            "Aggiorna saldi".to_owned()
        };
        let item = row(&sub, &title);
        item.setEnabled(!balances.busy);
        symbol(&item, "arrow.clockwise");
        unsafe {
            item.setTarget(Some(delegate));
            item.setAction(Some(sel!(balances:)))
        }
    }
    parent.setSubmenu(Some(&sub))
}
fn fill(menu: &NSMenu, delegate: &MenuDelegate) {
    let app = &delegate.ivars().app;
    menu.removeAllItems();
    let mtm = menu.mtm();
    let data = delegate.ivars().app.usage.get().and_then(|u| u.get());
    let (mut provider, mut model, mut remaining) = {
        let activity = app.activity.lock().unwrap();
        let turn = activity
            .active
            .values()
            .next_back()
            .unwrap_or(&activity.last);
        (
            turn["provider"].as_str().unwrap_or("openai").to_owned(),
            turn["model"].as_str().unwrap_or_default().to_owned(),
            crate::quota::display(turn),
        )
    };
    if model.is_empty()
        && let Some((p, m)) = data.as_ref().and_then(|d| d.latest.as_ref())
    {
        provider = p.clone();
        model = m.clone();
    }
    if provider == "openai"
        && remaining.is_none()
        && let Ok(pool) = crate::catalog::read(&app.cat.dir.join("chatgpt-account-pool.json"))
        && pool["policy"]["enabled"] == true
        && pool["policy"]["mode"] == "switch"
        && let Some(id) = pool["policy"]["selectedAccountId"].as_str()
    {
        remaining = crate::quota::cached(&app.cat.dir, id)
            .best()
            .map(|v| u64::from(v.0));
    }
    let title = if model.is_empty() {
        "Codex Switch".into()
    } else {
        crate::indicator::short_name(&model)
    };
    summary(menu, &provider, &title, remaining, data.as_ref());
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    if let Some(s) = &data {
        usage_menu(menu, s);
    }
    let native = if provider == "openai" {
        remaining
    } else {
        crate::catalog::read(&app.cat.dir.join("chatgpt-account-pool.json"))
            .ok()
            .and_then(|v| {
                let id = v["policy"]["selectedAccountId"].as_str()?;
                app.activity.lock().unwrap().account_quota(id).or_else(|| {
                    crate::quota::cached(&app.cat.dir, id)
                        .best()
                        .map(|x| u64::from(x.0))
                })
            })
    };
    provider_menu(menu, delegate, data.as_ref(), native);
    if !delegate.ivars().preview
        && !app.cat.dir.join("before-connect.toml").exists()
        && app.cat.current().is_ok_and(|c| c.listed.is_empty())
    {
        let connect = row(menu, "Collega Codex…");
        connect.setEnabled(true);
        symbol(&connect, "link");
        unsafe {
            connect.setTarget(Some(delegate));
            connect.setAction(Some(sel!(connectCodex:)))
        }
    }
    let open = row(menu, "Apri Codex Switch…");
    open.setEnabled(true);
    symbol(&open, "macwindow");
    unsafe {
        open.setTarget(Some(delegate));
        open.setAction(Some(sel!(openPanel:)))
    };
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    if !delegate.ivars().preview {
        let item = row(menu, "Dynamic Island");
        item.setEnabled(true);
        item.setState((crate::indicator::mode(&app.cat.dir) != "off") as isize);
        unsafe {
            item.setTarget(Some(delegate));
            item.setAction(Some(sel!(setIndicator:)))
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
    }
    let quit = row(menu, "Esci da Codex Switch");
    quit.setEnabled(true);
    symbol(&quit, "power");
    // NSApplication implements terminate: on the main responder chain.
    unsafe {
        quit.setAction(Some(sel!(terminate:)));
        quit.setTarget(Some(&NSApplication::sharedApplication(mtm)));
    }
}
struct State {
    balances: Arc<Mutex<Balances>>,

    app: Arc<App>,
    panel: OnceCell<crate::panel::Panel>,
    preview: bool,
    runtime: Option<tokio::runtime::Handle>,
}
define_class!(
 #[unsafe(super=NSObject)]
 #[thread_kind=MainThreadOnly]
 #[ivars=State]
 struct MenuDelegate;
 unsafe impl NSObjectProtocol for MenuDelegate{}
 impl MenuDelegate{
 #[unsafe(method(connectCodex:))]
 fn connect_codex(&self,_sender:&NSMenuItem){
    if self.ivars().preview{return}
    let alert=objc2_app_kit::NSAlert::new(self.mtm());
    alert.setMessageText(&NSString::from_str("Collegare Codex a Codex Switch?"));
    alert.setInformativeText(&NSString::from_str("Salveremo una copia di config.toml e useremo il router locale sulla porta 4202. Lascia aperto Codex Switch durante le chat."));
    alert.addButtonWithTitle(&NSString::from_str("Collega"));alert.addButtonWithTitle(&NSString::from_str("Annulla"));
    if alert.runModal()!=1000{return}
    let result=self.ivars().app.cat.current().and_then(|cat|crate::setup::connect(&cat,true));
    let message=objc2_app_kit::NSAlert::new(self.mtm());
    let label=match result{Ok(())=>"Collegato. Chiudi e riapri Codex.".into(),Err(e)=>format!("Collegamento non riuscito. {e}")};
    message.setMessageText(&NSString::from_str(&label));message.runModal();
 }
 #[unsafe(method(openPanel:))]
 fn open_panel(&self,_sender:Option<&objc2::runtime::AnyObject>){
 if let Some(rt)=&self.ivars().runtime&&crate::webpanel::open(self.mtm(),self.ivars().app.clone(),rt.clone()).is_ok(){return}
 let panel=self.ivars().panel.get_or_init(||crate::panel::Panel::new(self.mtm(),self,self.ivars().preview));
 panel.show(&self.ivars().app);
 #[allow(deprecated)] NSApplication::sharedApplication(self.mtm()).activateIgnoringOtherApps(true);
 }
 #[unsafe(method(changeSetting:))]
 fn change_setting(&self,sender:&objc2_app_kit::NSButton){
 if let Some(p)=self.ivars().panel.get(){p.change(&self.ivars().app,sender)}
 }
 #[unsafe(method(toggleRow:))]
 fn toggle_row(&self,sender:&objc2_app_kit::NSButton){
 if let Some(p)=self.ivars().panel.get(){p.toggle(&self.ivars().app,sender)}
 }
 #[unsafe(method(setIndicator:))]
 fn set_indicator(&self,sender:&NSMenuItem){
 let app=&self.ivars().app;
 if !self.ivars().preview&&crate::indicator::select(&app.cat.dir,usize::from(sender.state()==0),&app.activity).is_err(){eprintln!("Cannot save activity indicator setting")}
 }
 #[unsafe(method(balances:))]
 fn balances(&self,_sender:&NSMenuItem){
    if self.ivars().preview{return}
    let cache=self.ivars().balances.clone();
    {let mut data=cache.lock().unwrap();if data.busy{return}data.busy=true;}
    let app=self.ivars().app.clone();
    std::thread::spawn(move||{
        let result=app.cat.current().and_then(|c|tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(c.balances()));
        let mut data=cache.lock().unwrap();
        data.busy=false;data.values=result.unwrap_or_default();
        data.at=Some(if data.values.as_object().is_some_and(|o|!o.is_empty()){chrono::Local::now().format("%H:%M").to_string()}else{"dati non disponibili".into()});
    });
 }
 #[unsafe(method(refresh:))]
 fn refresh(&self,_sender:&objc2::runtime::AnyObject){
 if let Some(p)=self.ivars().panel.get(){p.reload(&self.ivars().app)}
 }
 }
 unsafe impl NSApplicationDelegate for MenuDelegate{
 #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
 fn reopen(&self,_app:&NSApplication,_has_windows:bool)->bool{
     self.open_panel(sel!(openPanel:),None);false
 }
 }
 unsafe impl NSMenuDelegate for MenuDelegate{
 #[unsafe(method(menuNeedsUpdate:))]
 fn update(&self,menu:&NSMenu){fill(menu,self)}
 }
);
pub fn run(state: Arc<App>, preview: bool, open: bool, runtime: Option<tokio::runtime::Handle>) {
    let mtm = MainThreadMarker::new().expect("main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(if preview {
        NSApplicationActivationPolicy::Accessory
    } else {
        NSApplicationActivationPolicy::Regular
    });
    // Route standard editing shortcuts to the focused WebKit text field.
    let main = NSMenu::new(mtm);
    let application = NSMenu::new(mtm);
    let root = NSMenuItem::new(mtm);
    root.setTitle(&NSString::from_str("Codex Switch"));
    root.setSubmenu(Some(&application));
    main.addItem(&root);
    for (title, action, key) in [
        ("Nascondi Codex Switch", sel!(hide:), "h"),
        ("Esci da Codex Switch", sel!(terminate:), "q"),
    ] {
        unsafe {
            application.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            );
        }
    }
    let edit = NSMenu::new(mtm);
    let item = NSMenuItem::new(mtm);
    item.setTitle(&NSString::from_str("Modifica"));
    item.setSubmenu(Some(&edit));
    main.addItem(&item);
    for (title, action, key) in [
        ("Annulla", sel!(undo:), "z"),
        ("Taglia", sel!(cut:), "x"),
        ("Copia", sel!(copy:), "c"),
        ("Incolla", sel!(paste:), "v"),
        ("Seleziona tutto", sel!(selectAll:), "a"),
        ("Chiudi", sel!(performClose:), "w"),
    ] {
        unsafe {
            edit.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            );
        }
    }
    app.setMainMenu(Some(&main));
    let status = NSStatusBar::systemStatusBar().statusItemWithLength(27.);
    crate::indicator::set_mark(&status, mtm, "openai", "");
    if !preview {
        crate::indicator::install(
            status.clone(),
            crate::indicator::mode(&state.cat.dir),
            &state.activity,
        );
    }
    state
        .usage
        .get_or_init(|| crate::tray_usage::Cache::start(&state.cat.dir));
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    let obj = MenuDelegate::alloc(mtm).set_ivars(State {
        balances: Default::default(),

        app: state,
        runtime,
        preview,
        panel: OnceCell::new(),
    });
    // NSObject is initialized once and retained until the event loop returns.
    let delegate: Retained<MenuDelegate> = unsafe { msg_send![super(obj), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    menu.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    fill(&menu, &delegate);
    status.setMenu(Some(&menu));
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("BC_TEST_PANEL") {
        let p = crate::panel::Panel::new(mtm, &delegate, true);
        p.verify(&delegate.ivars().app, std::path::Path::new(&dir));
        return;
    }
    if open {
        delegate.open_panel(sel!(openPanel:), None);
    }
    app.run();
    menu.setDelegate(None);
}
