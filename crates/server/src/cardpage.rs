//! The small pages outside the web app: signing in the desktop and sync apps,
//! and the release links of quarantine notices. One card on the window's
//! ground, in the look of the web app's sign-in and in the light or dark
//! theme of the system. Their Content-Security-Policy (set by the caller)
//! allows inline styles, but no pictures.

const STYLE: &str = r##"
:root { color-scheme: light; --bg: #f2f6fc; --glow: rgba(64, 177, 254, .36); --glow2: rgba(49, 103, 237, .16); --card: rgba(255, 255, 255, .74); --field: rgba(255, 255, 255, .8); --text: #10162e; --muted: #4e5872; --border: rgba(18, 32, 92, .19); --link: #2b55db; --danger: #c22f45; --rim: rgba(255, 255, 255, .95); --shade: rgba(18, 32, 92, .34); }
@media (prefers-color-scheme: dark) { :root { color-scheme: dark; --bg: #141724; --glow: rgba(49, 103, 237, .28); --glow2: rgba(35, 57, 193, .38); --card: rgba(30, 34, 54, .74); --field: rgba(10, 12, 28, .4); --text: #eceffa; --muted: #a3abc2; --border: rgba(255, 255, 255, .18); --link: #a3c0fb; --danger: #f0637b; --rim: rgba(255, 255, 255, .13); --shade: rgba(2, 4, 14, .74); } }
* { box-sizing: border-box; }
body { position: relative; isolation: isolate; overflow-x: hidden; margin: 0; min-height: 100vh; display: grid; grid-template-columns: minmax(0, 400px); place-content: center; padding: 32px 16px; color: var(--text); font: 15px/1.5 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif; background: radial-gradient(62vw 58vh at 0 0, var(--glow), transparent 74%) fixed, radial-gradient(46vw 52vh at 100% 0, var(--glow2), transparent 72%) fixed, radial-gradient(64vw 62vh at 100% 100%, var(--glow), transparent 74%) fixed, var(--bg); }
body::before { content: ""; position: absolute; z-index: -1; left: 50%; top: 50%; width: min(330px, 72vw); aspect-ratio: 1 / 1.06; transform: translate(-16%, -72%); border-radius: 48px; background: linear-gradient(135deg, #40b1fe 4%, #3167ed 48%, #2339c1 96%); box-shadow: 0 44px 90px -34px rgba(35, 57, 193, .7); }
main { padding: 32px 30px 28px; border-radius: 24px; background: var(--card); -webkit-backdrop-filter: blur(26px) saturate(1.5); backdrop-filter: blur(26px) saturate(1.5); box-shadow: inset 1px 1px 0 var(--rim), 0 0 0 1px rgba(18, 32, 92, .06), 0 28px 56px -14px var(--shade); }
h1 { margin: 0 0 8px; font-size: 21px; font-weight: 600; line-height: 1.25; }
p { margin: 0 0 16px; } main > :last-child { margin-bottom: 0; }
a { color: var(--link); font-weight: 600; text-decoration: none; } a:hover { text-decoration: underline; }
form { margin: 0 0 16px; }
input { width: 100%; margin: 0 0 10px; padding: 10px 12px; border: 1px solid var(--border); border-radius: 9px; background: var(--field); color: inherit; font: inherit; }
input::placeholder { color: var(--muted); opacity: 1; }
button, .button { display: block; width: 100%; margin: 6px 0 0; padding: 10px 18px; border: 0; border-radius: 9px; background: linear-gradient(135deg, #3167ed, #2849d0); box-shadow: inset 0 1px 0 rgba(255, 255, 255, .3), 0 10px 22px -12px rgba(35, 57, 193, .9); color: #fff; font: inherit; font-weight: 600; text-align: center; cursor: pointer; }
button:hover, .button:hover { filter: brightness(1.07); text-decoration: none; }
input:focus-visible, button:focus-visible, a:focus-visible { outline: 2px solid var(--link); outline-offset: 2px; }
.hint { color: var(--muted); } .fine { color: var(--muted); font-size: 12.5px; } .error { color: var(--danger); font-size: 13.5px; }
.box { margin: 0 0 16px; padding: 12px 14px; border: 1px solid var(--border); border-radius: 12px; background: var(--field); overflow-wrap: anywhere; } .box div { margin-top: 3px; color: var(--muted); font-size: 13px; }
/* The pane rises and the shape comes out from behind it, as on the sign-in page. */
@media (prefers-reduced-motion: no-preference) {
  main { animation: rise .42s cubic-bezier(.25, 1, .5, 1); } body::before { animation: behind 1s cubic-bezier(.25, 1, .5, 1) .08s backwards; }
  button, .button { transition: filter .14s ease, scale .24s cubic-bezier(.34, 1.45, .64, 1); } button:active, .button:active { scale: .97; }
}
@keyframes rise { from { opacity: 0; transform: translateY(16px) scale(.97); } }
@keyframes behind { from { opacity: 0; transform: translate(-50%, -50%) scale(.86); } }
"##;

/// The page: `heading` is plain text, `body` is HTML.
pub fn html(heading: &str, body: &str) -> String {
    let heading = crate::xml::escape(heading);
    format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{heading}</title>\
         <style>{STYLE}</style><body><main><h1>{heading}</h1>{body}</main></body>"
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_heading_is_text_and_the_body_is_html() {
        let p = super::html("A <b> & \"c\"", "<p>x</p>");
        assert!(p.contains("<title>A &lt;b&gt; &amp;") && p.contains("<h1>A &lt;b&gt; &amp;") && !p.contains("A <b>"));
        assert!(p.contains("</h1><p>x</p></main>"));
        // The policy of these pages allows no pictures and no scripts.
        assert!(!p.contains("url(") && !p.contains("<script"));
    }
}
