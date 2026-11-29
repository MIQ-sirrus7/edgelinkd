use rquickjs::{Ctx, Function, Result};

// The three CommonJS sources and licenses are vendored at the versions pinned
// by Node-RED's package-lock.json. Evaluate them once per realm on first use.
pub(super) fn load<'js>(ctx: Ctx<'js>) -> Result<Function<'js>> {
    const SOURCE: &str = concat!(
        "(function () { const base64 = {}; (function(exports){\n",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../3rd-party/function-buffer/base64-js/index.js")),
        "\n})(base64); const ieee = {}; (function(exports){\n",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../3rd-party/function-buffer/ieee754/index.js")),
        "\n})(ieee); const api = {}; (function(exports, require){\n",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../3rd-party/function-buffer/buffer/index.js")),
        "\n})(api, name => ({'base64-js': base64, ieee754: ieee})[name]); return api.Buffer; })()"
    );
    ctx.eval(SOURCE)
}
