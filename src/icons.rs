//! Reuse the project's bundled marks. Template images adapt to the menu bar
//! appearance. Opaque artwork must keep its own colours.
use objc2::{AnyThread, rc::Retained};
use objc2_app_kit::{NSCompositingOperation, NSImage};
use objc2_foundation::{NSData, NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;
use std::collections::HashMap;
macro_rules! mark {
    ($name:literal) => {
        include_bytes!(concat!("../assets/marks/", $name))
    };
}
macro_rules! extra {
    ($name:literal) => {
        include_bytes!(concat!("../assets/extra/", $name))
    };
}
fn asset(id: &str) -> Option<(&'static [u8], bool)> {
    Some(match id {
        "openai" | "openai-api" | "chatgpt-web" | "" => (mark!("openai.png"), true),
        "deepseek" => (mark!("deepseek.png"), true),
        "openrouter" => (mark!("openrouter.png"), true),
        "grok-api" | "grok-oauth" => (mark!("grok.png"), true),
        "anthropic-api" => (mark!("anthropic.png"), true),
        "antigravity-oauth" => (mark!("antigravity.svg"), false),
        "github-copilot" => (mark!("github-copilot.svg"), true),
        "local" | "ollama-cloud" => (mark!("ollama.png"), true),
        "lmstudio" => (extra!("lmstudio.svg"), true),
        "refuseless" => (mark!("refuseless.png"), false),
        "devin-cli" => (extra!("cognition.svg"), true),
        "chutes" => (mark!("chutes.svg"), true),
        "clinepass" => (mark!("cline.png"), false),
        "mistral" => (extra!("mistral.svg"), false),
        "kilo-free" => (mark!("kilo-free.svg"), true),
        "meta" => (mark!("meta.png"), true),
        "venice" => (mark!("venice.png"), false),
        "nousresearch" => (mark!("nousresearch.png"), false),
        "qwen-plan" => (mark!("qwen.png"), true),
        "minimax-token-plan" => (mark!("minimax.png"), true),
        "groq" => (extra!("groq.svg"), true),
        "fireworks" => (extra!("fireworks.svg"), true),
        "together" => (extra!("together.png"), false),
        "huggingface" => (extra!("huggingface.svg"), false),
        "siliconflow" => (extra!("siliconflow.png"), false),
        "nvidia-nim" => (extra!("nvidia.svg"), true),
        k if k.starts_with("commandcode") => (mark!("commandcode.png"), false),
        k if k.starts_with("opencode") => (mark!("opencode-free.svg"), true),
        k if k.starts_with("kimi") => (mark!("kimi.png"), true),
        k if k.starts_with("zai-") => (mark!("zai.png"), true),
        _ => return None,
    })
}
// The bundled favicons have different transparent margins. Fit each
// mark into the same 17 pt square without changing the status item's width.
fn visible_square(id: &str) -> (f64, f64, f64) {
    match id {
        "openai" | "openai-api" | "chatgpt-web" | "" => (20., 20., 128.),
        "anthropic-api" => (19., 19., 128.),
        "grok-api" | "grok-oauth" => (7., 7., 128.),
        "qwen-plan" => (8., 8., 128.),
        "venice" => (44., 44., 256.),
        k if k.starts_with("kimi") => (17., 17., 128.),
        _ => (0., 0., 1.),
    }
}
#[allow(deprecated)]
fn fitted(id: &str, source: Retained<NSImage>) -> Retained<NSImage> {
    let (x, y, side) = visible_square(id);
    let target = NSSize::new(17., 17.);
    if x == 0. {
        source.setSize(target);
        return source;
    }
    let original = source.size();
    let src = NSRect::new(
        NSPoint::new(original.width * x / side, original.height * y / side),
        NSSize::new(
            original.width * (side - 2. * x) / side,
            original.height * (side - 2. * y) / side,
        ),
    );
    // Draw once at Retina resolution; cache the result for subsequent turns.
    let raster = NSSize::new(34., 34.);
    let output = NSImage::initWithSize(NSImage::alloc(), raster);
    output.lockFocus();
    source.drawInRect_fromRect_operation_fraction(
        NSRect::new(NSPoint::new(0., 0.), raster),
        src,
        NSCompositingOperation::SourceOver,
        1.,
    );
    output.unlockFocus();
    output.setSize(target);
    output
}
thread_local! {static CACHE:RefCell<HashMap<String,Retained<NSImage>>>=RefCell::new(HashMap::new());}
pub fn image(id: &str) -> Option<Retained<NSImage>> {
    CACHE.with_borrow_mut(|cache| {
        if let Some(img) = cache.get(id) {
            return Some(img.clone());
        }
        let image = asset(id)
            .and_then(|(bytes, template)| {
                let img = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(bytes))?;
                let img = fitted(id, img);
                img.setTemplate(template);
                Some(img)
            })
            .or_else(|| {
                NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &NSString::from_str(if id == "bedrock" { "cloud.fill" } else { "cpu" }),
                    Some(&NSString::from_str("Codex Switch")),
                )
            })?;
        if cache.len() < 64 {
            cache.insert(id.into(), image.clone());
        }
        Some(image)
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn openai_mark_fills_the_status_slot() {
        let (inset, _, side) = visible_square("openai");
        let visible = 17. * 86. / (side - 2. * inset);
        assert!((16.5..=17.).contains(&visible));
    }
    #[test]
    fn menus_use_shared_family_marks() {
        for id in [
            "openai",
            "deepseek",
            "openrouter",
            "kimi-api",
            "opencode-go-responses",
            "commandcode-messages",
            "mistral",
            "refuseless",
        ] {
            assert!(!asset(id).unwrap().0.is_empty());
        }
        assert_eq!(asset("opencode-go"), asset("opencode-free"));
    }
}
