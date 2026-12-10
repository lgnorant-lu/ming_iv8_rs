//! EmbeddedV8Kernel: the primary kernel implementation using v8 crate.
// SAFETY: remaining expects are OOM-only or logic invariants
#![expect(clippy::expect_used, reason = "OOM or logic invariant")]

use crate::config::EnvironmentMap;
use crate::error::IV8Error;
use crate::kernel::{EvalOpts, KernelConfig};
use crate::state::RuntimeState;

type ExposedCallback = Box<dyn Fn(&[String]) -> Result<String, String> + Send + 'static>;
use crate::shims::browser_profile::DEFAULT_PROFILE;
use crate::v8_init::ensure_v8_initialized;
use iv8_profile::BehaviorConfig;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

/// Process-wide lock for Isolate construct/dispose.
/// Concurrent full template install + multi-threaded V8 platform can hang when
/// a second isolate is created while another is mid-init or mid-dispose
/// (Python: 2nd thread JSContext while first still alive, or after Drop races).
/// Serialize construction and teardown only — not eval.
/// Cross-ref: TODO-native K-ISOLATE-INIT-SERIAL.
static KERNEL_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());

/// Live full kernels by creator thread.
/// A second *full* JSContext on another thread while any kernel is still alive
/// can hang inside V8 shared RO-heap / FunctionTemplate install ( empirically
/// 15–60s+ no return). Same-thread multi-kernel is OK. Worker isolates skip
/// full surface install and are out of this map.
/// Fail-fast with IV8Error instead of hanging (K-ISOLATE-INIT-SERIAL).
static LIVE_FULL_KERNELS: LazyLock<(Mutex<HashMap<ThreadId, usize>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(HashMap::new()), Condvar::new()));

/// Max wait for other threads to drop full kernels before create (avoid V8 hang).
/// Cross-thread concurrent full-isolate install is unsafe; we serialize by waiting.
/// 5s is enough for normal close(); longer means stuck owner (don't mask as hang).
const LIVE_KERNEL_WAIT: Duration = Duration::from_secs(5);

fn live_full_kernels_guard_begin() -> Result<(), IV8Error> {
    let tid = std::thread::current().id();
    let (lock, cv) = &*LIVE_FULL_KERNELS;
    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    let start = std::time::Instant::now();
    let deadline = start + LIVE_KERNEL_WAIT;
    let mut did_wait = false;
    loop {
        let other_live = map.iter().any(|(t, n)| *t != tid && *n > 0);
        if !other_live {
            *map.entry(tid).or_insert(0) += 1;
            if did_wait {
                crate::telemetry::kernel_lifecycle_wait(start.elapsed().as_millis() as u64, false);
            }
            return Ok(());
        }
        did_wait = true;
        let now = std::time::Instant::now();
        if now >= deadline {
            let waited_ms = start.elapsed().as_millis() as u64;
            crate::telemetry::kernel_lifecycle_timeout(waited_ms);
            return Err(IV8Error::Internal(
                "timed out waiting for another thread to release its full JSContext/kernel \
                 before creating one on this thread (V8 multi-isolate + full template install \
                 can hang if concurrent). Close()/drop other kernels first. \
                 See TODO-native K-ISOLATE-INIT-SERIAL."
                    .into(),
            ));
        }
        let wait = deadline.saturating_duration_since(now);
        let (m, _timeout_result) = cv
            .wait_timeout(map, wait)
            .unwrap_or_else(|e| e.into_inner());
        map = m;
    }
}

fn live_full_kernels_guard_end() {
    let tid = std::thread::current().id();
    let (lock, cv) = &*LIVE_FULL_KERNELS;
    let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = map.get_mut(&tid) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            map.remove(&tid);
        }
    }
    cv.notify_all();
}

/// Decrements LIVE_FULL_KERNELS only if init fails before kernel is returned.
/// On success, `forget` so Drop of kernel owns the slot.
struct LiveFullKernelInitSlot {
    active: bool,
}

impl LiveFullKernelInitSlot {
    fn acquire() -> Result<Self, IV8Error> {
        live_full_kernels_guard_begin()?;
        Ok(Self { active: true })
    }

    fn commit(mut self) {
        self.active = false;
    }
}

impl Drop for LiveFullKernelInitSlot {
    fn drop(&mut self) {
        if self.active {
            live_full_kernels_guard_end();
        }
    }
}

/// document.write workaround shim (REQ-DOM-008).
/// Replaces document.write with insertAdjacentHTML-based implementation.
///
/// Uses a persistent insertion-point tracker so that multiple document.write
/// calls append sequentially rather than all inserting at the same anchor.
/// Primary path: body.insertAdjacentHTML('beforeend'), creating body if needed.
/// If a currentScript anchor exists, the first write inserts after it and
/// subsequent writes append after the previously written content.
pub(crate) const DOCUMENT_WRITE_SHIM: &str = r#"
(function() {
    if (typeof document === 'undefined') return;

    // Persistent insertion point: tracks where the next write should go.
    // - null  => no write has happened yet; use currentScript or body
    // - node  => insert after this node (a sentinel comment we insert)
    var __iv8_write_anchor = null;

    function ensureBody() {
        if (document.body) return document.body;
        if (!document.documentElement) {
            // No documentElement either — create the full chain
            var html = document.createElement('html');
            document.appendChild(html);
        }
        var body = document.createElement('body');
        document.documentElement.appendChild(body);
        return body;
    }

    // Q070 deep: html5ever via insertAdjacentHTML materializes full fragment
    // (including <script> nodes). document.write then executes classic scripts
    // (WHATWG dynamic markup — scripts run; insertAdjacentHTML alone would not).
    function resolveScriptUrl(src) {
        try {
            if (typeof location !== 'undefined' && location.href) {
                return new URL(src, location.href).href;
            }
        } catch (e) {}
        return src;
    }
    function runScriptCode(code, scriptEl) {
        if (!code) return;
        var prev = document.currentScript;
        try {
            if (scriptEl) {
                try { document.currentScript = scriptEl; } catch (e0) {}
            }
            (0, eval)(code);
        } catch (e) {
            try {
                if (typeof console !== 'undefined' && console.error) {
                    console.error('document.write script error', e);
                }
            } catch (e2) {}
        } finally {
            try { document.currentScript = prev; } catch (e3) {}
        }
    }
    function loadAndRunExternalScript(src, scriptEl) {
        var url = resolveScriptUrl(src);
        try {
            var x = new XMLHttpRequest();
            x.open('GET', url, false);
            x.send();
            if (x.status >= 200 && x.status < 400) {
                runScriptCode(x.responseText, scriptEl);
            }
        } catch (e) {
            try {
                if (typeof console !== 'undefined' && console.error) {
                    console.error('document.write external script error', e);
                }
            } catch (e2) {}
        }
    }
    function runScriptElement(el) {
        if (!el || el.__iv8Ran) return;
        var typ = (el.getAttribute && el.getAttribute('type')) || '';
        if (/module|importmap/i.test(typ)) {
            if (typeof globalThis.__iv8EvalModule === 'function') {
                try {
                    globalThis.__iv8EvalModule(
                        el.textContent || '',
                        (el.getAttribute && el.getAttribute('src')) || ''
                    );
                    el.__iv8Ran = true;
                } catch (e) {}
            }
            return;
        }
        var src = el.getAttribute && el.getAttribute('src');
        if (src) {
            loadAndRunExternalScript(src, el);
        } else {
            runScriptCode(el.textContent || el.innerHTML || el.text || '', el);
        }
        el.__iv8Ran = true;
    }
    function runNewScripts(parent, beforeCount) {
        if (!parent) return;
        var list = parent.getElementsByTagName
            ? parent.getElementsByTagName('script')
            : document.getElementsByTagName('script');
        for (var i = beforeCount; i < list.length; i++) {
            runScriptElement(list[i]);
        }
    }
    function countScripts(root) {
        if (!root || !root.getElementsByTagName) {
            return document.getElementsByTagName('script').length;
        }
        return root.getElementsByTagName('script').length;
    }
    // Fallback when insertAdjacentHTML drops script-only fragments (html5ever edge).
    function materializeScriptsFallback(html, parent) {
        if (!html || !parent) return;
        var re = /<script(\s[^>]*)?>([\s\S]*?)<\/script>/gi;
        var m;
        while ((m = re.exec(html)) !== null) {
            var attrStr = m[1] || '';
            var el = document.createElement('script');
            var am;
            var are = /([^\s=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|(\S+)))?/g;
            while ((am = are.exec(attrStr)) !== null) {
                var k = am[1].toLowerCase();
                if (k.charAt(0) === '/') continue;
                var val = am[2] != null ? am[2] : (am[3] != null ? am[3] : (am[4] != null ? am[4] : ''));
                try { el.setAttribute(k, val); } catch (e) {}
            }
            if (!(el.getAttribute && el.getAttribute('src'))) {
                try { el.textContent = m[2] || ''; } catch (e2) {}
            }
            parent.appendChild(el);
            // appendChild hook runs classic scripts
        }
    }
    function writeInto(parent, position, html) {
        var before = countScripts(parent);
        try {
            parent.insertAdjacentHTML(position, html);
        } catch (e) {
            return false;
        }
        var after = countScripts(parent);
        if (after > before) {
            runNewScripts(parent, before);
        } else if (/<script[\s>]/i.test(html)) {
            materializeScriptsFallback(html, parent);
        }
        return true;
    }

    function insertAdjacentFromNode(node, position, html) {
        // Comment nodes may lack insertAdjacentHTML; use Element.prototype.
        var fn = null;
        try {
            if (node && typeof node.insertAdjacentHTML === 'function') {
                fn = node.insertAdjacentHTML;
            }
        } catch (e) {}
        if (!fn && typeof Element !== 'undefined' && Element.prototype.insertAdjacentHTML) {
            fn = Element.prototype.insertAdjacentHTML;
        }
        if (!fn) throw new TypeError('insertAdjacentHTML unavailable');
        return fn.call(node, position, html);
    }

    function lastElementChildOf(parent) {
        if (!parent) return null;
        if (parent.lastElementChild) return parent.lastElementChild;
        var n = parent.lastChild;
        while (n && n.nodeType !== 1) n = n.previousSibling;
        return n;
    }
    function cleanupWriteMarkers(root) {
        try {
            var marks = (root || document).querySelectorAll
                ? (root || document).querySelectorAll('[data-iv8-write]')
                : [];
            for (var i = marks.length - 1; i >= 0; i--) {
                var m = marks[i];
                if (m && m.parentNode) m.parentNode.removeChild(m);
            }
        } catch (e) {}
    }

    function doWrite(html) {
        // Case 1: parse-time / currentScript — insert afterend SCRIPT (correct insertion point).
        // Sequential writes: afterend of previous write anchor (last inserted element).
        if (__iv8_write_anchor === null) {
            var script = document.currentScript;
            if (script && script.parentNode) {
                try {
                    var root1 = script.parentNode;
                    var before1 = countScripts(root1);
                    var nextBefore = script.nextSibling;
                    try {
                        script.insertAdjacentHTML('afterend', html);
                    } catch (e0) {
                        try { insertAdjacentFromNode(script, 'afterend', html); } catch (e00) {}
                    }
                    if (countScripts(root1) <= before1 && /<script[\s>]/i.test(html)) {
                        materializeScriptsFallback(html, root1);
                    } else {
                        runNewScripts(root1, before1);
                    }
                    // Anchor = last new element between script and former next sibling
                    var walk = script.nextSibling;
                    var lastEl = null;
                    while (walk && walk !== nextBefore) {
                        if (walk.nodeType === 1) lastEl = walk;
                        walk = walk.nextSibling;
                    }
                    __iv8_write_anchor = lastEl || script;
                    return;
                } catch(e) {
                    __iv8_write_anchor = null;
                }
            }
        }

        // Case 2: subsequent write after previous anchor
        if (__iv8_write_anchor && __iv8_write_anchor.parentNode) {
            try {
                var root2 = __iv8_write_anchor.parentNode;
                var before2 = countScripts(root2);
                var next2 = __iv8_write_anchor.nextSibling;
                try {
                    __iv8_write_anchor.insertAdjacentHTML('afterend', html);
                } catch (e1) {
                    try { insertAdjacentFromNode(__iv8_write_anchor, 'afterend', html); } catch (e2) {}
                }
                if (countScripts(root2) <= before2 && /<script[\s>]/i.test(html)) {
                    materializeScriptsFallback(html, root2);
                } else {
                    runNewScripts(root2, before2);
                }
                var w2 = __iv8_write_anchor.nextSibling;
                var last2 = null;
                while (w2 && w2 !== next2) {
                    if (w2.nodeType === 1) last2 = w2;
                    w2 = w2.nextSibling;
                }
                if (last2) __iv8_write_anchor = last2;
                return;
            } catch(e) {
                __iv8_write_anchor = null;
            }
        }

        // Case 3: body append (post-load / no currentScript)
        var body = ensureBody();
        if (writeInto(body, 'beforeend', html)) {
            __iv8_write_anchor = lastElementChildOf(body);
            return;
        }

        // Case 4: documentElement
        if (document.documentElement) {
            writeInto(document.documentElement, 'beforeend', html);
            __iv8_write_anchor = lastElementChildOf(document.documentElement);
        }
    }

    document.write = function() {
        var html = Array.prototype.join.call(arguments, '');
        // Layer C: during StreamingHtmlParser page_load, inject into tokenizer input.
        // Layer C: prefer native stream inject (MarkAsUndetectable-safe property access).
        if (document.__iv8StreamParse) {
            try {
                if (typeof __iv8StreamWriteNative === 'function') {
                    __iv8StreamWriteNative(html);
                    return;
                }
            } catch (es0) {}
            try {
                if (typeof __iv8StreamWrite === 'function') {
                    __iv8StreamWrite(html);
                    return;
                }
            } catch (es) {}
        }
        // Deep open stream: buffer + progressive reparse (tokenizer-adjacent).
        // Each write re-parses the cumulative buffer so mid-stream DOM is visible,
        // approximating HTML parser re-entry after document.open().
        if (document.__iv8OpenStream) {
            document.__iv8OpenBuf = (document.__iv8OpenBuf || '') + html;
            try {
                var href = (typeof location !== 'undefined' && location.href) ? location.href : '';
                var buf = document.__iv8OpenBuf;
                // Progressive: rebuild now; keep stream flags after load.
                __iv8__.page.load({ baseURL: href, html: buf || '<html><body></body></html>' });
                document.__iv8OpenStream = true;
                document.__iv8OpenBuf = buf;
                try { document.readyState = 'loading'; } catch (e0) {}
            } catch (e1) {}
            return;
        }
        doWrite(html);
    };
    document.writeln = function() {
        var args = Array.prototype.slice.call(arguments);
        document.write(args.join(' ') + '\n');
    };
    document.open = function() {
        // Q070 deep open: reset write stream; clear tree; enter loading.
        __iv8_write_anchor = null;
        try {
            while (document.firstChild) {
                document.removeChild(document.firstChild);
            }
        } catch (e) {
            try {
                if (document.documentElement) {
                    document.documentElement.innerHTML = '';
                }
            } catch (e2) {}
        }
        try { document.readyState = 'loading'; } catch (e3) {}
        // Marker: next write(s) until close rebuild a full document via parse.
        document.__iv8OpenStream = true;
        document.__iv8OpenBuf = '';
        return document;
    };
    document.close = function() {
        try {
            if (document.__iv8OpenStream && document.__iv8OpenBuf) {
                var html = String(document.__iv8OpenBuf);
                document.__iv8OpenStream = false;
                document.__iv8OpenBuf = '';
                __iv8_write_anchor = null;
                // Rebuild via full html5ever parse (deep open/write/close).
                // __iv8__ is MarkAsUndetectable: typeof undefined, boolean-false, but
                // property access (__iv8__.page.load) still works — never truthiness-test it.
                var loaded = false;
                try {
                    var href = (typeof location !== 'undefined' && location.href) ? location.href : '';
                    __iv8__.page.load({ baseURL: href, html: html });
                    loaded = true;
                } catch (el) {}
                if (loaded) {
                    try {
                        var te = document.querySelector('title');
                        if (te && te.textContent) {
                            try { document.title = te.textContent; } catch (et) {}
                        }
                    } catch (et2) {}
                    return;
                }
                // Fallback: body path
                var body = ensureBody();
                body.insertAdjacentHTML('beforeend', html);
            }
        } catch (e0) {}
        try {
            if (document.readyState === 'loading') {
                document.readyState = 'complete';
            }
        } catch (e) {}
        try {
            document.__iv8OpenStream = false;
            document.__iv8OpenBuf = '';
        } catch (e2) {}
    };

    // createElement('script') + appendChild should run classic inline scripts.
    try {
        if (typeof Node !== 'undefined' && Node.prototype && Node.prototype.appendChild
            && !Node.prototype.appendChild.__iv8ScriptExec) {
            var _origAC = Node.prototype.appendChild;
            Node.prototype.appendChild = function(child) {
                var r = _origAC.call(this, child);
                try {
                    if (child && child.nodeName === 'SCRIPT' && !child.__iv8Ran) {
                        var typ = (child.getAttribute && child.getAttribute('type')) || '';
                        if (/module|importmap/i.test(typ)) {
                            // ESM: host may evaluate via __iv8EvalModule if present.
                            if (typeof globalThis.__iv8EvalModule === 'function') {
                                var msrc = child.getAttribute && child.getAttribute('src');
                                var mcode = child.textContent || child.innerHTML || '';
                                try {
                                    globalThis.__iv8EvalModule(mcode, msrc || '');
                                    child.__iv8Ran = true;
                                } catch (em) {}
                            }
                            return r;
                        }
                        var src = child.getAttribute && child.getAttribute('src');
                        if (src) {
                            loadAndRunExternalScript(src, child);
                        } else {
                            var code = child.textContent || child.innerHTML || child.text || '';
                            runScriptCode(code, child);
                        }
                        child.__iv8Ran = true;
                    }
                } catch (e) {}
                return r;
            };
            try { Node.prototype.appendChild.__iv8ScriptExec = true; } catch (e) {}
        }
    } catch (e) {}
})();
"#;

/// Minimal TextEncoder/TextDecoder polyfill for V8.
///
/// The generated IDL surface (iv8-surface) installs `TextEncoder`/`TextDecoder`
/// constructors with correct class name + toStringTag for fingerprint fidelity,
/// but their `encode`/`decode` methods are non-functional skeletons (returned
/// `v8::null` via `default_value_for_type` before the v0.8.63 type_conv fix).
/// This shim overrides the prototype methods unconditionally so they produce
/// real Uint8Array / string results regardless of which constructor is in use.
const TEXT_ENCODER_SHIM: &str = r#"
(function() {
    function _textEncoderThis(self) {
        if (self == null || (typeof TextEncoder !== 'undefined' && !(self instanceof TextEncoder))) {
            // Allow brand via prototype walk when ctor replaced
            if (self == null || typeof self !== 'object') {
                throw new TypeError('Illegal invocation');
            }
            var cur = Object.getPrototypeOf(self);
            var found = false;
            for (var k = 0; k < 20; k++) {
                if (cur === TextEncoder.prototype) { found = true; break; }
                if (!cur) break;
                cur = Object.getPrototypeOf(cur);
            }
            if (!found) throw new TypeError('Illegal invocation');
        }
        return self;
    }
    TextEncoder.prototype.encode = function(str) {
        _textEncoderThis(this);
        str = str === undefined ? '' : String(str);
        var arr = [];
        for (var i = 0; i < str.length; i++) {
            var c = str.charCodeAt(i);
            if (c < 0x80) { arr.push(c); }
            else if (c < 0x800) { arr.push(0xC0 | (c >> 6)); arr.push(0x80 | (c & 0x3F)); }
            else if (c >= 0xD800 && c <= 0xDBFF) {
                var c2 = str.charCodeAt(++i);
                var cp = 0x10000 + ((c - 0xD800) << 10) + (c2 - 0xDC00);
                arr.push(0xF0 | (cp >> 18));
                arr.push(0x80 | ((cp >> 12) & 0x3F));
                arr.push(0x80 | ((cp >> 6) & 0x3F));
                arr.push(0x80 | (cp & 0x3F));
            }
            else { arr.push(0xE0 | (c >> 12)); arr.push(0x80 | ((c >> 6) & 0x3F)); arr.push(0x80 | (c & 0x3F)); }
        }
        return new Uint8Array(arr);
    };
    Object.defineProperty(TextEncoder.prototype, 'encoding', {
        get: function() { _textEncoderThis(this); return 'utf-8'; },
        enumerable: true, configurable: true
    });

    var _decoders = new WeakMap();
    function _getDecoderState(dec) {
        var s = _decoders.get(dec);
        if (!s) { s = { encoding: 'utf-8', fatal: false, ignoreBOM: false, pending: [] }; _decoders.set(dec, s); }
        return s;
    }
    function _decodeUTF8(bytes, fatal) {
        var str = '';
        var i = 0;
        while (i < bytes.length) {
            var b = bytes[i];
            if (b < 0x80) { str += String.fromCharCode(b); i++; }
            else if (b < 0xC0) {
                if (fatal) throw new TypeError('Invalid UTF-8 sequence');
                str += '\uFFFD'; i++;
            }
            else if (b < 0xE0) {
                if (i + 1 >= bytes.length) { if (fatal) throw new TypeError('Invalid UTF-8'); str += '\uFFFD'; i++; continue; }
                var b2 = bytes[i+1];
                if ((b2 & 0xC0) !== 0x80) { if (fatal) throw new TypeError('Invalid UTF-8'); str += '\uFFFD'; i++; continue; }
                str += String.fromCharCode(((b & 0x1F) << 6) | (b2 & 0x3F));
                i += 2;
            }
            else if (b < 0xF0) {
                if (i + 2 >= bytes.length) { if (fatal) throw new TypeError('Invalid UTF-8'); str += '\uFFFD'; i++; continue; }
                var b2 = bytes[i+1], b3 = bytes[i+2];
                if ((b2 & 0xC0) !== 0x80 || (b3 & 0xC0) !== 0x80) { if (fatal) throw new TypeError('Invalid UTF-8'); str += '\uFFFD'; i++; continue; }
                var cp = ((b & 0x0F) << 12) | ((b2 & 0x3F) << 6) | (b3 & 0x3F);
                if (cp >= 0xD800 && cp <= 0xDFFF) { if (fatal) throw new TypeError('Invalid UTF-8'); str += '\uFFFD'; }
                else { str += String.fromCharCode(cp); }
                i += 3;
            }
            else {
                if (i + 3 >= bytes.length) { if (fatal) throw new TypeError('Invalid UTF-8'); str += '\uFFFD'; i++; continue; }
                var b2 = bytes[i+1], b3 = bytes[i+2], b4 = bytes[i+3];
                if ((b2 & 0xC0) !== 0x80 || (b3 & 0xC0) !== 0x80 || (b4 & 0xC0) !== 0x80) { if (fatal) throw new TypeError('Invalid UTF-8'); str += '\uFFFD'; i++; continue; }
                var cp = ((b & 0x07) << 18) | ((b2 & 0x3F) << 12) | ((b3 & 0x3F) << 6) | (b4 & 0x3F);
                cp -= 0x10000;
                str += String.fromCharCode(0xD800 | (cp >> 10), 0xDC00 | (cp & 0x3FF));
                i += 4;
            }
        }
        return str;
    }
    function _textDecoderThis(self) {
        if (self == null || typeof self !== 'object') {
            throw new TypeError('Illegal invocation');
        }
        if (typeof TextDecoder !== 'undefined' && self instanceof TextDecoder) {
            return self;
        }
        var cur = Object.getPrototypeOf(self);
        for (var k = 0; k < 20; k++) {
            if (cur === TextDecoder.prototype) return self;
            if (!cur) break;
            cur = Object.getPrototypeOf(cur);
        }
        throw new TypeError('Illegal invocation');
    }
    TextDecoder.prototype.decode = function(buf, options) {
        _textDecoderThis(this);
        var state = _getDecoderState(this);
        if (buf === undefined || buf === null) { return ''; }
        var arr;
        if (buf instanceof ArrayBuffer) { arr = new Uint8Array(buf); }
        else if (buf instanceof Uint8Array) { arr = buf; }
        else if (buf.buffer) { arr = new Uint8Array(buf.buffer, buf.byteOffset || 0, buf.byteLength); }
        else { arr = new Uint8Array(buf); }

        var bytes;
        var stream = options && options.stream;
        if (stream && state.pending.length > 0) {
            bytes = new Uint8Array(state.pending.concat(Array.from(arr)));
            state.pending = [];
        } else {
            bytes = arr;
        }

        // Check for incomplete sequence at end
        var validLen = bytes.length;
        if (stream) {
            var last = bytes.length - 1;
            while (last >= 0 && validLen > 0) {
                var b = bytes[last];
                if (b < 0x80) { break; }
                if (b >= 0xC0) {
                    var expected = b < 0xE0 ? 2 : (b < 0xF0 ? 3 : 4);
                    if (bytes.length - last < expected) {
                        validLen = last;
                        for (var k = last; k < bytes.length; k++) { state.pending.push(bytes[k]); }
                    }
                    break;
                }
                last--;
            }
        }

        var slice = validLen < bytes.length ? bytes.subarray(0, validLen) : bytes;
        return _decodeUTF8(slice, state.fatal);
    };
    Object.defineProperty(TextDecoder.prototype, 'encoding', {
        get: function() { return _getDecoderState(_textDecoderThis(this)).encoding; },
        enumerable: true, configurable: true
    });
    Object.defineProperty(TextDecoder.prototype, 'fatal', {
        get: function() { return _getDecoderState(_textDecoderThis(this)).fatal; },
        enumerable: true, configurable: true
    });
    Object.defineProperty(TextDecoder.prototype, 'ignoreBOM', {
        get: function() { return _getDecoderState(_textDecoderThis(this)).ignoreBOM; },
        enumerable: true, configurable: true
    });
    var origTDC = TextDecoder;
    TextDecoder = function TextDecoder(label, options) {
        var obj = Object.create(origTDC.prototype);
        var state = { encoding: 'utf-8', fatal: false, ignoreBOM: false, pending: [] };
        if (options) {
            state.fatal = !!options.fatal;
            state.ignoreBOM = !!options.ignoreBOM;
        }
        if (label && typeof label === 'string') {
            var l = label.toLowerCase();
            if (l === 'utf-8' || l === 'utf8' || l === 'utf-8' || l === 'unicode-1-1-utf-8') {
                state.encoding = 'utf-8';
            }
        }
        _decoders.set(obj, state);
        return obj;
    };
    TextDecoder.prototype = origTDC.prototype;
    Object.defineProperty(TextDecoder.prototype, 'constructor', { value: TextDecoder, writable: true, configurable: true, enumerable: false });
})();
"#;

fn is_valid_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first == '$' || first.is_ascii_alphabetic()) {
        return false;
    }
    chars.all(|ch| ch == '_' || ch == '$' || ch.is_ascii_alphanumeric())
}

/// The embedded V8 kernel — owns an Isolate + Context.
pub struct EmbeddedV8Kernel {
    pub(crate) isolate: v8::OwnedIsolate,
    pub(crate) context: v8::Global<v8::Context>,
    environment: Arc<EnvironmentMap>,
    pub creator_thread: std::thread::ThreadId,
    pub(crate) worker_mode: bool,
}

// SAFETY: EmbeddedV8Kernel is effectively single-threaded. The Isolate
// is entered by at most one thread at a time (enforced by creator_thread
// check). We need Send to move the kernel from the init thread (with
// large stack) back to the caller thread after V8 template creation.
unsafe impl Send for EmbeddedV8Kernel {}

// ─── Window dimension native getter callbacks ─────────────────────
// Defined locally per v0.8.65 design: keep window getters in
// embedded_v8.rs to avoid expanding native_env.rs API surface.
macro_rules! window_f64_getter_cb {
    ($name:ident, $path:literal, $field:ident, $default:expr) => {
        unsafe extern "C" fn $name(info: *const v8::FunctionCallbackInfo) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let info_ref = unsafe { &*info };
                v8::callback_scope!(unsafe scope, info_ref);
                let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
                let isolate: &v8::Isolate = &*scope;
                let state = crate::state::RuntimeState::get(isolate);
                // D-111: user_overrides > BrowserProfile > DEFAULT_PROFILE
                // (do not let baseline env win over profile; do not ignore user_keys)
                let val = state
                    .environment
                    .get_user_f64($path)
                    .unwrap_or_else(|| state.profile.map(|p| p.$field).unwrap_or($default));
                rv.set(v8::Number::new(scope, val).into());
            }));
        }
    };
}
window_f64_getter_cb!(
    window_inner_width_cb,
    "window.innerWidth",
    window_inner_width,
    DEFAULT_PROFILE.window_inner_width
);
window_f64_getter_cb!(
    window_inner_height_cb,
    "window.innerHeight",
    window_inner_height,
    DEFAULT_PROFILE.window_inner_height
);
window_f64_getter_cb!(
    window_outer_width_cb,
    "window.outerWidth",
    window_outer_width,
    DEFAULT_PROFILE.window_outer_width
);
window_f64_getter_cb!(
    window_outer_height_cb,
    "window.outerHeight",
    window_outer_height,
    DEFAULT_PROFILE.window_outer_height
);
window_f64_getter_cb!(
    window_device_pixel_ratio_cb,
    "window.devicePixelRatio",
    device_pixel_ratio,
    DEFAULT_PROFILE.device_pixel_ratio
);

// Window position/scroll: env user override only; default 0 (no BrowserProfile fields yet).
macro_rules! window_f64_env_cb {
    ($name:ident, $path:literal, $default:expr) => {
        unsafe extern "C" fn $name(info: *const v8::FunctionCallbackInfo) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let info_ref = unsafe { &*info };
                v8::callback_scope!(unsafe scope, info_ref);
                let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
                let isolate: &v8::Isolate = &*scope;
                let state = crate::state::RuntimeState::get(isolate);
                let val = state
                    .environment
                    .get_user_f64($path)
                    .unwrap_or($default);
                rv.set(v8::Number::new(scope, val).into());
            }));
        }
    };
}
window_f64_env_cb!(window_screen_x_cb, "window.screenX", 0.0);
window_f64_env_cb!(window_screen_y_cb, "window.screenY", 0.0);
// Chrome: screenLeft/Top alias screenX/Y
unsafe extern "C" fn window_screen_left_cb(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
        let isolate: &v8::Isolate = &*scope;
        let state = crate::state::RuntimeState::get(isolate);
        let val = state
            .environment
            .get_user_f64("window.screenLeft")
            .or_else(|| state.environment.get_user_f64("window.screenX"))
            .unwrap_or(0.0);
        rv.set(v8::Number::new(scope, val).into());
    }));
}
unsafe extern "C" fn window_screen_top_cb(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
        let isolate: &v8::Isolate = &*scope;
        let state = crate::state::RuntimeState::get(isolate);
        let val = state
            .environment
            .get_user_f64("window.screenTop")
            .or_else(|| state.environment.get_user_f64("window.screenY"))
            .unwrap_or(0.0);
        rv.set(v8::Number::new(scope, val).into());
    }));
}
window_f64_env_cb!(window_scroll_x_cb, "window.scrollX", 0.0);
window_f64_env_cb!(window_scroll_y_cb, "window.scrollY", 0.0);
// Chrome: pageXOffset/pageYOffset are aliases of scrollX/scrollY (same values).
// Prefer window.pageXOffset user key, else window.scrollX (and same for Y).
unsafe extern "C" fn window_page_x_offset_cb(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
        let isolate: &v8::Isolate = &*scope;
        let state = crate::state::RuntimeState::get(isolate);
        let val = state
            .environment
            .get_user_f64("window.pageXOffset")
            .or_else(|| state.environment.get_user_f64("window.scrollX"))
            .unwrap_or(0.0);
        rv.set(v8::Number::new(scope, val).into());
    }));
}
unsafe extern "C" fn window_page_y_offset_cb(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
        let isolate: &v8::Isolate = &*scope;
        let state = crate::state::RuntimeState::get(isolate);
        let val = state
            .environment
            .get_user_f64("window.pageYOffset")
            .or_else(|| state.environment.get_user_f64("window.scrollY"))
            .unwrap_or(0.0);
        rv.set(v8::Number::new(scope, val).into());
    }));
}

unsafe extern "C" fn worker_constructor_cb(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let args = v8::FunctionCallbackArguments::from_function_callback_info(info_ref);
        let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
        let isolate: &v8::Isolate = &*scope;
        let state = crate::state::RuntimeState::get(isolate);
        if !args.is_construct_call() {
            let msg = crate::v8_utils::v8_string(scope, "Failed to construct 'Worker': Please use the 'new' operator");
            let exc = v8::Exception::type_error(scope, msg);
            scope.throw_exception(exc);
            return;
        }
        if args.length() < 1 {
            let msg = crate::v8_utils::v8_string(scope, "Failed to construct 'Worker': 1 argument required");
            let exc = v8::Exception::type_error(scope, msg);
            scope.throw_exception(exc);
            return;
        }
        let script_url = args.get(0).to_rust_string_lossy(scope);
        // Worker options: { type: "module" | "classic" } — module uses eval_module path later.
        let mut worker_type_module = false;
        if args.length() >= 2 && args.get(1).is_object() {
            let opts: v8::Local<v8::Object> = unsafe { v8::Local::cast_unchecked(args.get(1)) };
            let type_key = crate::v8_utils::v8_string(scope, "type");
            if let Some(tv) = opts.get(scope, type_key.into()) {
                let ts = tv.to_rust_string_lossy(scope);
                if ts.eq_ignore_ascii_case("module") {
                    worker_type_module = true;
                }
            }
        }
        let script_source = resolve_worker_script(isolate, &script_url);
        // Prefix a marker the worker bootstrap can detect for module evaluation.
        let script_source = if worker_type_module {
            format!("/*__iv8_worker_module*/\n{script_source}")
        } else {
            script_source
        };
        // Snapshot ResourceBundle entries for worker module static import graph.
        let module_sources: Vec<(String, String)> = if worker_type_module {
            let bundle = state.resource_bundle.borrow();
            bundle
                .iter()
                .map(|(url, res)| (url.clone(), res.body_text()))
                .collect()
        } else {
            Vec::new()
        };
        let profile = state.profile.unwrap_or(&DEFAULT_PROFILE);
        let worker_id = state.workers.borrow().len() as u64;
        let handle = crate::shims::worker::spawn_worker_with_modules(
            script_source,
            script_url,
            profile,
            worker_id,
            module_sources,
        );
        let worker_obj = v8::Object::new(scope);
        let new_target = args.new_target();
        if new_target.is_object() {
            let nt_obj: v8::Local<v8::Object> = unsafe { v8::Local::cast_unchecked(new_target) };
            let proto_key = crate::v8_utils::v8_string(scope, "prototype");
            if let Some(proto_val) = nt_obj.get(scope, proto_key.into()) {
                if proto_val.is_object() {
                    let _ = worker_obj.set_prototype(scope, proto_val);
                }
            }
        }
        let id_key = crate::v8_utils::v8_string(scope, "__iv8WorkerId");
        let _ = worker_obj.set(scope, id_key.into(), v8::Number::new(scope, worker_id as f64).into());
        let onmsg_key = crate::v8_utils::v8_string(scope, "onmessage");
        let _ = worker_obj.set(scope, onmsg_key.into(), v8::null(scope).into());
        let onerror_key = crate::v8_utils::v8_string(scope, "onerror");
        let _ = worker_obj.set(scope, onerror_key.into(), v8::null(scope).into());
        state.workers.borrow_mut().push(handle);
        let worker_global = v8::Global::new(scope, worker_obj);
        state.worker_objects.borrow_mut().insert(worker_id, worker_global);
        let worker_obj_local = v8::Local::new(scope, state.worker_objects.borrow().get(&worker_id).unwrap());
        rv.set(worker_obj_local.into());
    }));
}

unsafe extern "C" fn worker_post_message_cb(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let args = v8::FunctionCallbackArguments::from_function_callback_info(info_ref);
        let isolate: &v8::Isolate = &*scope;
        let state = crate::state::RuntimeState::get(isolate);
        if args.length() < 1 {
            let msg = crate::v8_utils::v8_string(scope, "Failed to execute 'postMessage' on 'Worker': 1 argument required");
            let exc = v8::Exception::type_error(scope, msg);
            scope.throw_exception(exc);
            return;
        }
        let this = args.this();
        let id_key = crate::v8_utils::v8_string(scope, "__iv8WorkerId");
        let id_val = this.get(scope, id_key.into());
        let worker_id = match id_val.and_then(|v| v.number_value(scope)) {
            Some(n) => n as u64,
            None => return,
        };
        let data = args.get(0);
        let context = scope.get_current_context();
        match crate::shims::structured_clone::serialize_value(scope, context, data) {
            Ok(bytes) => {
                let workers = state.workers.borrow();
                for handle in workers.iter() {
                    if handle.worker_id == worker_id {
                        let _ = handle.tx.send(crate::shims::worker::WorkerMessage::PostMessage(bytes));
                        break;
                    }
                }
            }
            Err(e) => {
                let msg = crate::v8_utils::v8_string(scope, &e);
                let exc = v8::Exception::type_error(scope, msg);
                scope.throw_exception(exc);
            }
        }
    }));
}

unsafe extern "C" fn worker_terminate_cb(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let args = v8::FunctionCallbackArguments::from_function_callback_info(info_ref);
        let isolate: &v8::Isolate = &*scope;
        let state = crate::state::RuntimeState::get(isolate);
        let this = args.this();
        let id_key = crate::v8_utils::v8_string(scope, "__iv8WorkerId");
        let id_val = this.get(scope, id_key.into());
        if let Some(n) = id_val.and_then(|v| v.number_value(scope)) {
            let worker_id = n as u64;
            let mut workers = state.workers.borrow_mut();
            if let Some(idx) = workers.iter().position(|h| h.worker_id == worker_id) {
                let mut handle = workers.remove(idx);
                handle.terminate();
            }
            state.worker_objects.borrow_mut().remove(&worker_id);
        }
    }));
}

fn resolve_worker_script(isolate: &v8::Isolate, url: &str) -> String {
    let state = crate::state::RuntimeState::get(isolate);
    let bundle = state.resource_bundle.borrow();
    if let Some(resource) = bundle.get(url) {
        return String::from_utf8_lossy(&resource.body).to_string();
    }
    if url.starts_with("blob:") || url.starts_with("data:") {
        if let Some(src) = url.split(',').nth(1) {
            return percent_decode(src);
        }
    }
    String::new()
}

/// Resolve against a single import map table (imports or one scope table).
fn map_lookup(map: &std::collections::HashMap<String, String>, specifier: &str) -> Option<String> {
    if let Some(mapped) = map.get(specifier) {
        return Some(mapped.clone());
    }
    let mut best: Option<(usize, String)> = None;
    for (k, v) in map.iter() {
        if k.ends_with('/') && specifier.starts_with(k.as_str()) {
            let n = k.len();
            if best.as_ref().map(|(bn, _)| n > *bn).unwrap_or(true) {
                best = Some((n, format!("{}{}", v, &specifier[n..])));
            }
        }
    }
    best.map(|(_, u)| u)
}

/// Resolve module specifier: scopes → imports → absolute → relative → as-is.
fn resolve_esm_url(state: &RuntimeState, specifier: &str, referrer_url: Option<&str>) -> String {
    // 1) scopes: longest matching scope prefix against referrer URL
    if let Some(ref_url) = referrer_url {
        let scopes = state.esm_import_scopes.borrow();
        let mut best_scope: Option<(usize, &std::collections::HashMap<String, String>)> = None;
        for (scope_url, table) in scopes.iter() {
            if ref_url.starts_with(scope_url.as_str()) {
                let n = scope_url.len();
                if best_scope.as_ref().map(|(bn, _)| n > *bn).unwrap_or(true) {
                    best_scope = Some((n, table));
                }
            }
        }
        if let Some((_, table)) = best_scope {
            if let Some(u) = map_lookup(table, specifier) {
                return u;
            }
        }
    }
    // 2) top-level imports
    {
        let map = state.esm_import_map.borrow();
        if let Some(u) = map_lookup(&map, specifier) {
            return u;
        }
    }
    // 3) absolute / data / scheme
    if specifier.starts_with("http://")
        || specifier.starts_with("https://")
        || specifier.starts_with("data:")
        || specifier.starts_with("blob:")
    {
        return specifier.to_string();
    }
    // 4) relative to referrer
    if let Some(ref_url) = referrer_url {
        if let Ok(base) = url::Url::parse(ref_url) {
            if let Ok(joined) = base.join(specifier) {
                return joined.to_string();
            }
        }
    }
    specifier.to_string()
}

fn load_module_source(state: &RuntimeState, url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("data:text/javascript,") {
        return Some(percent_decode(rest));
    }
    let bundle = state.resource_bundle.borrow();
    bundle
        .get(url)
        .map(|r| String::from_utf8_lossy(&r.body).to_string())
}

/// Resolve static `import` dependencies for ESM.
fn resolve_module_callback<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    _import_assertions: v8::Local<'s, v8::FixedArray>,
    referrer: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    use std::pin::pin;
    let scope = pin!(unsafe { v8::CallbackScope::new(context) });
    let mut scope = scope.init();
    let spec = specifier.to_rust_string_lossy(&scope);
    let isolate: &v8::Isolate = &*scope;
    let state = RuntimeState::get(isolate);
    let ref_url = {
        let hash = referrer.get_identity_hash().get();
        state.esm_module_urls.borrow().get(&hash).cloned()
    };
    let url = resolve_esm_url(state, &spec, ref_url.as_deref());
    let code = load_module_source(state, &url).unwrap_or_default();
    if code.is_empty() {
        let msg =
            crate::v8_utils::v8_string(&scope, &format!("Cannot resolve module '{spec}' → '{url}'"));
        let exc = v8::Exception::type_error(&scope, msg);
        scope.throw_exception(exc);
        return None;
    }
    let source_str = v8::String::new(&scope, &code)?;
    let name = v8::String::new(&scope, &url)?;
    let origin = v8::ScriptOrigin::new(
        &scope,
        name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        true,
        None,
    );
    let mut sc_source = v8::script_compiler::Source::new(source_str, Some(&origin));
    let module = v8::script_compiler::compile_module(&scope, &mut sc_source)?;
    let hash = module.get_identity_hash().get();
    state.esm_module_urls.borrow_mut().insert(hash, url);
    Some(module)
}

/// Dynamic `import()` host callback — resolve specifier from ResourceBundle / data: URL.
fn host_import_module_dynamically<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _host_defined_options: v8::Local<'s, v8::Data>,
    _resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let spec = specifier.to_rust_string_lossy(scope);
    let resolver = v8::PromiseResolver::new(scope)?;
    let promise = resolver.get_promise(scope);

    let isolate: &v8::Isolate = &*scope;
    let state = RuntimeState::get(isolate);
    let url = resolve_esm_url(state, &spec, None);
    let Some(code) = load_module_source(state, &url) else {
        let msg = crate::v8_utils::v8_string(
            scope,
            &format!("Failed to resolve module specifier '{spec}' → '{url}'"),
        );
        let exc = v8::Exception::type_error(scope, msg);
        let _ = resolver.reject(scope, exc);
        return Some(promise);
    };

    let source_str = match v8::String::new(scope, &code) {
        Some(s) => s,
        None => {
            let msg = crate::v8_utils::v8_string(scope, "module source too long");
            let exc = v8::Exception::error(scope, msg);
            let _ = resolver.reject(scope, exc);
            return Some(promise);
        }
    };
    let name = v8::String::new(scope, &url).unwrap_or_else(|| crate::v8_utils::v8_string(scope, "<import>"));
    let origin = v8::ScriptOrigin::new(
        scope,
        name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        true,
        None,
    );
    let mut sc_source = v8::script_compiler::Source::new(source_str, Some(&origin));
    let module = match v8::script_compiler::compile_module(scope, &mut sc_source) {
        Some(m) => m,
        None => {
            let m = crate::v8_utils::v8_string(scope, "module compile failed");
            let exc = v8::Exception::syntax_error(scope, m);
            let _ = resolver.reject(scope, exc);
            return Some(promise);
        }
    };
    {
        let hash = module.get_identity_hash().get();
        state.esm_module_urls.borrow_mut().insert(hash, url);
    }

    if module.instantiate_module(scope, resolve_module_callback) != Some(true) {
        let msg = crate::v8_utils::v8_string(scope, "module instantiate failed");
        let exc = v8::Exception::type_error(scope, msg);
        let _ = resolver.reject(scope, exc);
        return Some(promise);
    }
    match module.evaluate(scope) {
        Some(_) => {
            let ns = module.get_module_namespace();
            let _ = resolver.resolve(scope, ns);
        }
        None => {
            let msg = crate::v8_utils::v8_string(scope, "module evaluate failed");
            let exc = v8::Exception::error(scope, msg);
            let _ = resolver.reject(scope, exc);
        }
    }
    Some(promise)
}

fn percent_decode(input: &str) -> String {
    let mut result = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                result.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            result.push(b' ');
        } else {
            result.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&result).to_string()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl EmbeddedV8Kernel {
    /// Create a new embedded V8 kernel with the given configuration.
    ///
    /// Stack size is configured automatically (K-010):
    /// - Cargo: `.cargo/config.toml` `[env]` sets `RUST_MIN_STACK`
    /// - Rust embedders: `ensure_v8_initialized()` sets it if unset
    /// - Python: `threading.stack_size(128MB)` at module import
    ///
    /// For manual thread creation, use `thread::Builder::new().stack_size(128 * 1024 * 1024)`.
    pub fn new(config: KernelConfig) -> Result<Self, IV8Error> {
        ensure_v8_initialized();

        if !is_valid_js_identifier(&config.js_api_name) {
            return Err(IV8Error::Internal(format!(
                "invalid js_api name '{}': expected a JavaScript identifier",
                config.js_api_name
            )));
        }

        let random_seed = config.random_seed;
        let crypto_seed = config.crypto_seed;
        let time_freeze = config.time_freeze;
        let user_overrides = config.user_overrides;
        let browser_profile: Option<&'static crate::shims::browser_profile::BrowserProfile> =
            config.browser_profile.map(|bp| &*Box::leak(bp));
        let storage_path = config.storage_path;
        let mut local_storage_backend = config.local_storage;
        if let Some(ref path) = storage_path {
            if path.exists() {
                match local_storage_backend {
                    Some(ref store) => {
                        let _ = store.load_from_file(path);
                    }
                    None => {
                        let store = crate::dom::local_storage::LocalStorageStore::new();
                        let _ = store.load_from_file(path);
                        local_storage_backend = Some(store);
                    }
                }
            }
        }
        let strict_compat = config.strict_compat;
        let time_mode = config.time_mode;
        let js_api_name = config.js_api_name;
        let environment = Arc::new(EnvironmentMap::build(config.environment_overrides.as_ref()));
        let worker_mode = config.worker_mode;

        Self::init_kernel(
            environment,
            strict_compat,
            time_mode,
            js_api_name,
            browser_profile,
            local_storage_backend,
            random_seed,
            crypto_seed,
            time_freeze,
            user_overrides,
            worker_mode,
        )
    }

    fn init_kernel(
        environment: Arc<EnvironmentMap>,
        strict_compat: bool,
        time_mode: crate::state::TimeMode,
        js_api_name: String,
        browser_profile: Option<&'static crate::shims::browser_profile::BrowserProfile>,
        local_storage_backend: Option<crate::dom::local_storage::LocalStorageStore>,
        random_seed: Option<u64>,
        crypto_seed: Option<u64>,
        time_freeze: Option<f64>,
        user_overrides: crate::user_overrides::UserOverrides,
        worker_mode: bool,
    ) -> Result<Self, IV8Error> {
        // Wait for other threads' full kernels first — must NOT hold KERNEL_LIFECYCLE_LOCK
        // or Drop of the other kernel deadlocks (Drop also takes that lock).
        let live_slot = LiveFullKernelInitSlot::acquire()?;

        let _lifecycle_guard = KERNEL_LIFECYCLE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Install panic hook once — ensures panics are logged via telemetry
        // before PyO3's catch_unwind converts them to PanicException.
        static PANIC_HOOK_INSTALLED: std::sync::Once = std::sync::Once::new();
        PANIC_HOOK_INSTALLED.call_once(|| {
            let default_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let msg = info.to_string();
                crate::telemetry::rust_panic(&msg);
                default_hook(info);
            }));
        });

        // Install V8 fatal error handler (process-wide, once).
        static V8_FATAL_INSTALLED: std::sync::Once = std::sync::Once::new();
        V8_FATAL_INSTALLED.call_once(|| {
            fn fatal_handler(file: &str, line: i32, message: &str) {
                crate::telemetry::v8_fatal_error(file, line, message);
            }
            v8::V8::set_fatal_error_handler(fatal_handler);
        });

        // Profile timezone → process TZ (Deno/Chromium model). Must run before
        // isolate Date/Intl caches host zone. Multi-context different TZ in one
        // process is not supported; last writer wins (document in profile contract).
        if let Some(tz) = environment.get_str("timezone") {
            if !tz.is_empty() {
                // SAFETY: process-global TZ for ICU DefaultTimeZone; intentional.
                unsafe {
                    std::env::set_var("TZ", tz);
                }
            }
        }

        let mut isolate = v8::Isolate::new(
            v8::CreateParams::default().heap_limits(512 * 1024 * 1024, 4 * 1024 * 1024 * 1024),
        );

        // Reload host timezone into V8 Date/Intl caches after TZ env set.
        isolate.date_time_configuration_change_notification(v8::TimeZoneDetection::Redetect);

        // Set microtask policy to Explicit (we drive microtasks manually)
        isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);

        // Capture stack traces for uncaught exceptions (like Deno does).
        isolate.set_capture_stack_trace_for_uncaught_exceptions(true, 10);

        // Set OOM error handler.
        extern "C" fn oom_handler(location: *const std::ffi::c_char, details: &v8::OomDetails) {
            let loc = if location.is_null() {
                "<unknown>"
            } else {
                unsafe { std::ffi::CStr::from_ptr(location) }
                    .to_str()
                    .unwrap_or("<invalid>")
            };
            crate::telemetry::v8_oom(loc, details.is_heap_oom);
        }
        isolate.set_oom_error_handler(oom_handler);

        // K-ESM-LOADER: dynamic import() host hook (ResourceBundle / data: only).
        isolate.set_host_import_module_dynamically_callback(host_import_module_dynamically);

        // Install RuntimeState (with environment reference for V8 callbacks)
        RuntimeState::install(
            &mut isolate,
            RuntimeState::new(
                strict_compat,
                time_mode,
                js_api_name,
                environment.clone(),
                browser_profile,
                local_storage_backend,
            ),
        );

        // Create the main context with global_template for native window accessors
        let context = {
            v8::scope!(handle_scope, &mut isolate);

            let global_tmpl = v8::ObjectTemplate::new(handle_scope);
            macro_rules! window_f64_getter {
                ($name:literal, $cb:ident) => {
                    let getter = v8::FunctionTemplate::builder_raw($cb).build(handle_scope);
                    let key = v8::String::new(handle_scope, $name).unwrap();
                    // Chrome: accessor getter name is "get <prop>" (Q012).
                    let gname = v8::String::new(handle_scope, concat!("get ", $name)).unwrap();
                    getter.set_class_name(gname);
                    getter.remove_prototype();
                    global_tmpl.set_accessor_property(
                        key.into(),
                        Some(getter),
                        None,
                        v8::PropertyAttribute::NONE,
                    );
                };
            }
            window_f64_getter!("innerWidth", window_inner_width_cb);
            window_f64_getter!("innerHeight", window_inner_height_cb);
            window_f64_getter!("outerWidth", window_outer_width_cb);
            window_f64_getter!("outerHeight", window_outer_height_cb);
            window_f64_getter!("devicePixelRatio", window_device_pixel_ratio_cb);
            // v0.8.94 S2 A2: position/scroll as native global accessors (not WINDOW_EXTRAS data)
            window_f64_getter!("screenX", window_screen_x_cb);
            window_f64_getter!("screenY", window_screen_y_cb);
            window_f64_getter!("screenLeft", window_screen_left_cb);
            window_f64_getter!("screenTop", window_screen_top_cb);
            window_f64_getter!("scrollX", window_scroll_x_cb);
            window_f64_getter!("scrollY", window_scroll_y_cb);
            window_f64_getter!("pageXOffset", window_page_x_offset_cb);
            window_f64_getter!("pageYOffset", window_page_y_offset_cb);

            let context = v8::Context::new(
                handle_scope,
                v8::ContextOptions {
                    global_template: Some(global_tmpl),
                    ..Default::default()
                },
            );
            v8::Global::new(handle_scope, context)
        };

        let mut kernel = Self {
            isolate,
            context,
            environment,
            creator_thread: std::thread::current().id(),
            worker_mode,
        };

        // Install environment fields (navigator.*, screen.*, etc.) into global
        // Phase 1 only: static value injection via env_inject.
        // Phase 2 (native_env) runs after install_browser_surface_init
        // so that codegen EventTarget template is available for inheritance.
        let t0 = std::time::Instant::now();
        crate::telemetry::init_phase_start("install_environment");
        kernel.install_environment();
        crate::telemetry::init_phase_complete("install_environment", t0.elapsed().as_millis() as u64);

        // Install BrowserSurface (1284 IDL templates + 14 native behaviors).
        // Heap limits increased from default 1.4GB to 4GB to accommodate
        // 1284 FunctionTemplate creation without V8 GC IsOnCentralStack crash.
        let t1 = std::time::Instant::now();
        crate::telemetry::init_phase_start("install_browser_surface");
        kernel.install_browser_surface_init(worker_mode);
        crate::telemetry::init_phase_complete("install_browser_surface", t1.elapsed().as_millis() as u64);

        // Phase 2: install native environment objects (navigator, screen)

        // Phase 2: install native environment objects (navigator, screen)
        let t2 = std::time::Instant::now();
        crate::telemetry::init_phase_start("install_native_environment");
        kernel.install_native_environment();
        crate::telemetry::init_phase_complete("install_native_environment", t2.elapsed().as_millis() as u64);

        // Install anti-detection shims + JS shims (skip native behaviors
        // — already installed by install_browser_surface_init above).
        let t3 = std::time::Instant::now();
        crate::telemetry::init_phase_start("install_undetect_shims");
        kernel.install_undetect_shims(true);
        crate::telemetry::init_phase_complete("install_undetect_shims", t3.elapsed().as_millis() as u64);

        let t4 = std::time::Instant::now();
        crate::telemetry::init_phase_start("install_worker_constructor");
        kernel.install_worker_constructor();
        crate::telemetry::init_phase_complete("install_worker_constructor", t4.elapsed().as_millis() as u64);

        // Note: XHR_SHIM_JS is eval'd twice (install_xhr in install_browser_surface_init
        // + step 8 in install_undetect_shims). The second eval overwrites the codegen
        // constructor but prototype chain remains intact (fix_prototype_chains ran
        // before the overwrite, and V8 preserves the link). See TODO-infrastructure
        // "init flow double-eval" for long-term cleanup plan.

        // Install deterministic overrides (random_seed / crypto_seed / time_freeze)
        kernel.install_deterministic_overrides_from(random_seed, crypto_seed, time_freeze);

        // Readonly no-op setters on HTMLIFrameElement.prototype must land
        // before freeze (frozen protos reject defineProperty).
        if !kernel.worker_mode {
            kernel.with_global_scope(|scope, global| {
                crate::dom::binding::install_iframe_readonly_noop_setters(scope, global);
            });
        }

        kernel.freeze_all_prototypes();

        // RD-24: Document tree ops stay; URL global ctor is EXCLUDED from codegen.
        // FIX_PROTO / op-callback freeze still clobbers URL.prototype methods
        // (toString → native shell → "[object code]"). Re-apply URL_SHIM after freeze.
        // CANVAS2D likewise needs post-freeze factory wiring.
        // RECEIVER_SHIM re-applied last: freeze-time wrap is overwritten by
        // fix_op_callbacks / stringifier natives for MediaList.toString etc.
        if !kernel.worker_mode {
            kernel.eval(
                crate::canvas::binding::CANVAS2D_SHIM_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
            kernel.eval(
                crate::shims::url::URL_SHIM_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
            kernel.eval(
                crate::events::date_interceptor::DATE_TOSTRING_FIX_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
            kernel.eval(
                crate::kernel::post_hoc_fixes::RECEIVER_SHIM_FIX_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
        }

        // DOM templates are installed inside install_browser_surface_init
        // via install_dom_constructors() — no separate call needed.

        // Step 8: Install user-defined property overrides (highest priority).
        if !user_overrides.is_empty() {
            unsafe {
                kernel.isolate.enter();
            }
            {
                v8::scope!(handle_scope, &mut kernel.isolate);
                let context = v8::Local::new(handle_scope, &kernel.context);
                v8::scope_with_context!(scope, handle_scope, context);
                let global = context.global(scope);
                crate::user_overrides::install_user_overrides(scope, global, &user_overrides);
            }
            unsafe {
                kernel.isolate.exit();
            }
        }

        // Exit the isolate so it's not "entered" at rest.
        // This allows multiple JSContext instances to coexist without LIFO drop panic.
        // We re-enter before each eval/operation and exit after.
        // SAFETY: isolate was entered by v8::Isolate::new, we exit it here.
        unsafe {
            kernel.isolate.exit();
        }

        // Transfer LIVE_FULL_KERNELS ownership to EmbeddedV8Kernel::Drop.
        live_slot.commit();
        Ok(kernel)
    }

    fn freeze_all_prototypes(&mut self) {
        let worker_mode = self.worker_mode;
        self.with_global_scope(|scope, global| {
            let move_js = crate::v8_utils::v8_string(scope, iv8_surface::generated::install_all::GLOBAL_MOVE_JS);
            let _ = v8::Script::compile(scope, move_js, None).and_then(|s| s.run(scope));

            // INIT-2: skip pure no-op post-hoc blobs (CREATE_ELEMENT/IFRAME/SHADOW/DOM_GETTER).
            // WEBDRIVER_FIX kept only if still non-empty; currently no-op inventory — skip.
            // PLUGINS_FIX removed: native_env caches PluginArray/MimeTypeArray
            // with correct prototypes (INIT-2).

            // REQUEST_FIX removed: fetch owned by network::install_fetch (INIT-2).

            // INIT-4: receiver wraps after native methods land on prototypes.
            crate::telemetry::post_hoc_fix_start("RECEIVER_SHIM_FIX_JS");
            let recv_fix = crate::v8_utils::v8_string(
                scope,
                crate::kernel::post_hoc_fixes::RECEIVER_SHIM_FIX_JS,
            );
            let ok = v8::Script::compile(scope, recv_fix, None)
                .and_then(|s| s.run(scope))
                .is_some();
            crate::telemetry::post_hoc_fix_complete("RECEIVER_SHIM_FIX_JS", ok);

            // fix_accessor_properties installs codegen accessors only when the
            // prototype does not already own the property (generator skip-if-own).
            // chain_dom_prototypes no longer copies accessors onto DOM protos.
            // Together these preserve DOM template accessors (id, data, textContent)
            // without restore_dom_accessors.
            iv8_surface::generated::install_all::fix_accessor_properties(scope, global);
            // [Global] accessor fix — run in both Window and Worker mode.
            // In worker mode, fix_global_accessor_properties installs
            // WorkerGlobalScope attributes (self, location, navigator, etc.)
            // on globalThis. Window-only attributes are skipped via should_skip
            // check (they don't exist in worker context).
            iv8_surface::generated::install_all::fix_global_accessor_properties(scope, global);
            iv8_surface::generated::install_all::fix_global_operation_lengths(scope, global);
            // fix_operation_callbacks runs in install_browser_surface_init
            // (before shim JS evals) to avoid overwriting shim operations.

            // Comprehensive [Global] attribute accessor fix.
            // Uses GLOBAL_ATTR_METADATA from codegen to know which attrs are readonly/Replaceable.
            // For each [Global] attribute:
            //   - Missing -> install accessor (getter returns undefined, optional setter)
            //   - Data property -> convert to accessor (preserve value, optional setter)
            //   - Accessor -> wrap getter with receiver check, fix setter based on metadata
            crate::telemetry::post_hoc_fix_start("global_accessor_fix");
            let global_attr_meta: &[(&str, bool, bool)] =
                iv8_surface::generated::install_all::GLOBAL_ATTR_METADATA;
            let global_accessor_fix = crate::kernel::post_hoc_fixes::global_accessor_fix_js(global_attr_meta);
            let global_accessor_fix_str = crate::v8_utils::v8_string(scope, &global_accessor_fix);
            let ok = v8::Script::compile(scope, global_accessor_fix_str, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("global_accessor_fix", ok);

            // JS op callback replacement — disabled for now
            // let op_fix_js = crate::v8_utils::v8_string(scope, r#"
            //     (function() {
            //         var cbMap = globalThis.__iv8OpCallbacks;
            //         if (!cbMap) return;
            //         var replaced = [];
            //         var keys = Object.getOwnPropertyNames(cbMap);
            //         for (var i = 0; i < keys.length; i++) {
            //             var key = keys[i];
            //             var parts = key.split('.');
            //             if (parts.length !== 2) continue;
            //             var ifaceName = parts[0];
            //             var opName = parts[1];
            //             var realFn = cbMap[key];
            //             if (typeof realFn !== 'function') continue;
            //             try {
            //                 var ctor = globalThis[ifaceName];
            //                 if (!ctor || !ctor.prototype) continue;
            //                 var proto = ctor.prototype;
            //                 var desc = Object.getOwnPropertyDescriptor(proto, opName);
            //                 if (!desc || typeof desc.value !== 'function') continue;
            //                 var fnStr = '';
            //                 try { fnStr = desc.value.toString(); } catch(e) { continue; }
            //                 if (fnStr.indexOf('[native code]') === -1) continue;
            //                 Object.defineProperty(proto, opName, {
            //                     value: realFn,
            //                     writable: desc.writable !== false,
            //                     enumerable: desc.enumerable !== false,
            //                     configurable: true
            //                 });
            //                 replaced.push(key);
            //             } catch(e) {}
            //         }
            //         // Debug: store replaced operations on globalThis
            //         // globalThis.__iv8ReplacedOps = replaced;
            //         try { delete globalThis.__iv8OpCallbacks; } catch(e) {}
            //     })();
            // "#);
            // let _ = v8::Script::compile(scope, op_fix_js, None).and_then(|s| s.run(scope));

            let fix_proto_js = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::FIX_PROTO_JS);
            crate::telemetry::post_hoc_fix_start("fix_proto_js");
            let ok = v8::Script::compile(scope, fix_proto_js, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("fix_proto_js", ok);

            // Fix readonly attribute setters: idlharness expects setter=undefined
            // for readonly attributes. Some accessor wrappers install a JS setter.
            crate::telemetry::post_hoc_fix_start("READONLY_FIX_JS");
            let readonly_fix_js = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::READONLY_FIX_JS);
            let ok = v8::Script::compile(scope, readonly_fix_js, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("READONLY_FIX_JS", ok);

            // Fix operation .name and .length on key prototypes.
            crate::telemetry::post_hoc_fix_start("NAME_LENGTH_FIX_JS");
            let name_length_js = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::NAME_LENGTH_FIX_JS);
            let ok = v8::Script::compile(scope, name_length_js, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("NAME_LENGTH_FIX_JS", ok);

            crate::telemetry::post_hoc_fix_start("DESCRIPTOR_FIX_JS");
            let descriptor_fix = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::DESCRIPTOR_FIX_JS);
            let ok = v8::Script::compile(scope, descriptor_fix, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("DESCRIPTOR_FIX_JS", ok);

            // Dead post-hoc blobs removed (INIT-2): WEBDRIVER/CREATE_ELEMENT/
            // IFRAME/SHADOW_ROOT/DOM_GETTER — no longer defined or eval'd.

            crate::telemetry::post_hoc_fix_start("TO_STRING_TAG_FIX_JS");
            let tostring_tag_fix = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::TO_STRING_TAG_FIX_JS);
            let ok = v8::Script::compile(scope, tostring_tag_fix, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("TO_STRING_TAG_FIX_JS", ok);

            if !worker_mode {
                crate::telemetry::post_hoc_fix_start("WORKER_ONLY_DELETE_JS");
                let js = crate::v8_utils::v8_string(scope,
                    crate::kernel::post_hoc_fixes::WORKER_ONLY_DELETE_JS);
                let ok = v8::Script::compile(scope, js, None).and_then(|s| s.run(scope)).is_some();
                crate::telemetry::post_hoc_fix_complete("WORKER_ONLY_DELETE_JS", ok);
            }

            crate::telemetry::post_hoc_fix_start("FREEZE_ALL_JS");
            let js = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::FREEZE_ALL_JS);
            let ok = v8::Script::compile(scope, js, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("FREEZE_ALL_JS", ok);

            crate::telemetry::post_hoc_fix_start("FUNCTION_TO_STRING_FIX_JS");
            let js = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::FUNCTION_TO_STRING_FIX_JS);
            let ok = v8::Script::compile(scope, js, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("FUNCTION_TO_STRING_FIX_JS", ok);

            // Install the toString override as a genuine NATIVE, non-constructable
            // function (the JS pass above only tagged shims with __iv8_native).
            crate::telemetry::post_hoc_fix_start("FUNCTION_TO_STRING_NATIVE");
            let native_ok = install_native_fn_tostring(scope, global);
            crate::telemetry::post_hoc_fix_complete("FUNCTION_TO_STRING_NATIVE", native_ok);

            // After all post-hoc installs: hide internal bridge keys from enumeration.
            crate::telemetry::post_hoc_fix_start("HIDE_IV8_INTERNAL_ENUM_JS");
            let js = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::HIDE_IV8_INTERNAL_ENUM_JS);
            let ok = v8::Script::compile(scope, js, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("HIDE_IV8_INTERNAL_ENUM_JS", ok);

            crate::telemetry::post_hoc_fix_start("ERROR_STACK_ANONYMOUS_TO_EVAL_JS");
            let js = crate::v8_utils::v8_string(scope,
                crate::kernel::post_hoc_fixes::ERROR_STACK_ANONYMOUS_TO_EVAL_JS);
            let ok = v8::Script::compile(scope, js, None).and_then(|s| s.run(scope)).is_some();
            crate::telemetry::post_hoc_fix_complete("ERROR_STACK_ANONYMOUS_TO_EVAL_JS", ok);
        });
    }

    /// Assert we're on the creator thread (debug only).
    #[inline]
    fn assert_thread(&self) {
        debug_assert_eq!(
            std::thread::current().id(),
            self.creator_thread,
            "EmbeddedV8Kernel used from a different thread than creation"
        );
    }

    /// Get a reference to the environment map.
    pub fn environment(&self) -> &EnvironmentMap {
        &self.environment
    }

    /// Get a reference to the underlying isolate (for RuntimeState access).
    pub fn isolate_ref(&self) -> &v8::Isolate {
        &self.isolate
    }

    /// Evaluate JS source code and return the raw V8 Global value.
    pub fn eval(
        &mut self,
        source: &str,
        opts: EvalOpts,
    ) -> Result<v8::Global<v8::Value>, IV8Error> {
        self.assert_thread();

        // Enter isolate for this operation
        // SAFETY: we exit at the end of this function (or on error return)
        unsafe {
            self.isolate.enter();
        }

        let result = self.eval_inner(source, opts);

        // Run microtasks after each eval (matches browser behavior)
        self.isolate.perform_microtask_checkpoint();

        // Drain worker messages while still inside the isolate scope,
        // so onmessage callbacks can access JS variables from the eval.
        self.drain_worker_messages();

        // Exit isolate after operation
        unsafe {
            self.isolate.exit();
        }

        result
    }

    /// Inner eval implementation (isolate must already be entered).
    fn eval_inner(
        &mut self,
        source: &str,
        opts: EvalOpts,
    ) -> Result<v8::Global<v8::Value>, IV8Error> {
        v8::scope!(handle_scope, &mut self.isolate);
        let context = v8::Local::new(handle_scope, &self.context);
        v8::scope_with_context!(scope, handle_scope, context);

        // Create source string
        let source_str = v8::String::new(scope, source).ok_or_else(|| {
            IV8Error::Internal("failed to create V8 source string (too long?)".into())
        })?;

        // Set up script origin if provided
        let origin = if let Some(ref url) = opts.source_url {
            let name = v8::String::new(scope, url)
                .unwrap_or_else(|| crate::v8_utils::v8_string(scope, "<eval>"));
            Some(v8::ScriptOrigin::new(
                scope,
                name.into(),
                opts.line_offset,
                opts.column_offset,
                false,
                0,
                None,
                false,
                false,
                false,
                None,
            ))
        } else {
            None
        };

        // TryCatch scope
        v8::tc_scope!(tc, scope);

        // Compile
        let script = v8::Script::compile(tc, source_str, origin.as_ref());

        let script = match script {
            Some(s) => s,
            None => {
                // Extract compile error inline (tc type is known here)
                let msg = if let Some(exc) = tc.exception() {
                    exc.to_rust_string_lossy(tc)
                } else {
                    "unknown compile error".to_string()
                };
                let (line, col) = if let Some(m) = tc.message() {
                    (
                        m.get_line_number(tc).unwrap_or(0) as i32,
                        m.get_start_column() as i32,
                    )
                } else {
                    (0, 0)
                };
                return Err(IV8Error::Compile {
                    message: msg,
                    line,
                    column: col,
                });
            }
        };

        // Run
        let result = script.run(tc);

        // Check termination
        if tc.has_terminated() {
            return Err(IV8Error::Terminated);
        }

        // Check exception
        if tc.has_caught() {
            // SAFETY: guarded by has_caught() check above
            let exception = tc.exception().expect("has_caught but no exception");
            let message = exception.to_rust_string_lossy(tc);
            let stack = tc
                .stack_trace()
                .map(|s| s.to_rust_string_lossy(tc))
                .unwrap_or_default();

            let name = if exception.is_native_error() {
                if let Some(obj) = exception.to_object(tc) {
                    let name_key = crate::v8_utils::v8_string(tc, "name");
                    obj.get(tc, name_key.into())
                        .map(|v| v.to_rust_string_lossy(tc))
                        .unwrap_or_else(|| "Error".to_string())
                } else {
                    "Error".to_string()
                }
            } else {
                "Error".to_string()
            };

            return Err(IV8Error::Js {
                name,
                message,
                stack,
                value: None,
            });
        }

        let value = result.ok_or_else(|| {
            IV8Error::Internal("script.run returned None without exception".into())
        })?;

        // Increment eval count
        let isolate: &v8::Isolate = &*tc;
        let state = RuntimeState::get(isolate);
        state.increment_eval_count();

        Ok(v8::Global::new(tc, value))
    }

    /// Perform microtask checkpoint.
    pub fn drain_microtasks(&mut self) {
        unsafe {
            self.isolate.enter();
        }
        self.isolate.perform_microtask_checkpoint();
        unsafe {
            self.isolate.exit();
        }
    }

    /// Expose a Rust function to JS global scope.
    /// The function receives args as Vec<String> and returns Result<String, String>.
    /// (Simplified for v0.1 — M2 will add proper V8 value conversion.)
    pub fn expose_fn(&mut self, name: &str, callback: ExposedCallback) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);
            crate::expose::expose_function(scope, global, name, callback);
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Execute a closure with access to the V8 scope and global object.
    /// The isolate is entered before and exited after the closure runs.
    /// Use this for operations that need direct V8 API access from outside iv8-core.
    pub fn with_global_scope<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&v8::PinScope<'_, '_>, v8::Local<v8::Object>) -> R,
    {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);
            f(scope, global)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Layer C: expose `__iv8StreamWriteNative(html)` → tokenizer `push_front`.
    fn install_stream_write_bridge(&mut self) {
        unsafe extern "C" fn stream_write_native_cb(info: *const v8::FunctionCallbackInfo) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let info_ref = unsafe { &*info };
                v8::callback_scope!(unsafe scope, info_ref);
                let args = v8::FunctionCallbackArguments::from_function_callback_info(info_ref);
                let html = if args.length() >= 1 {
                    args.get(0).to_rust_string_lossy(scope)
                } else {
                    String::new()
                };
                let _ = crate::dom::parser::stream_write_active(&html);
            }));
        }
        self.with_global_scope(|scope, global| {
            let tmpl = v8::FunctionTemplate::builder_raw(stream_write_native_cb).build(scope);
            let f = crate::v8_utils::v8_fn(scope, &tmpl);
            let key = crate::v8_utils::v8_string(scope, "__iv8StreamWriteNative");
            let _ = global.set(scope, key.into(), f.into());
        });
    }

    /// Install the Worker constructor on the global object.
    /// Set the global object's __proto__ to DedicatedWorkerGlobalScope.prototype.
    /// Called when worker_mode=true, after install_browser_surface_init
    /// (which instantiates codegen templates including DedicatedWorkerGlobalScope)
    /// and before freeze_all_prototypes.
    pub fn set_worker_global_prototype(&mut self) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);

            let global = context.global(scope);

            let dwgs_key = crate::v8_utils::v8_string(scope, "DedicatedWorkerGlobalScope");
            if let Some(dwgs_val) = global.get(scope, dwgs_key.into()) {
                if let Ok(dwgs_obj) = <v8::Local<v8::Object>>::try_from(dwgs_val) {
                    let proto_key = crate::v8_utils::v8_string(scope, "prototype");
                    if let Some(proto_val) = dwgs_obj.get(scope, proto_key.into()) {
                        if let Ok(proto_obj) = <v8::Local<v8::Object>>::try_from(proto_val) {
                            let _ = global.set_prototype(scope, proto_obj.into());
                        }
                    }
                }
            }
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Creates a FunctionTemplate with worker_constructor_cb, installs
    /// postMessage and terminate on the prototype, and registers on global
    /// as "Worker" with DONT_ENUM.
    pub fn install_worker_constructor(&mut self) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);

            // WebIDL: Worker(scriptURL, options?) — .length === 1
            let tmpl = v8::FunctionTemplate::builder_raw(worker_constructor_cb)
                .length(1)
                .build(scope);
            tmpl.set_class_name(crate::v8_utils::v8_string(scope, "Worker"));

            let proto = tmpl.prototype_template(scope);

            let post_msg_tmpl = v8::FunctionTemplate::builder_raw(worker_post_message_cb).length(1).build(scope);
            let post_msg_name = crate::v8_utils::v8_string(scope, "postMessage");
            post_msg_tmpl.set_class_name(post_msg_name);
            proto.set(post_msg_name.into(), post_msg_tmpl.into());

            let term_tmpl = v8::FunctionTemplate::builder_raw(worker_terminate_cb).build(scope);
            let term_name = crate::v8_utils::v8_string(scope, "terminate");
            term_tmpl.set_class_name(term_name);
            proto.set(term_name.into(), term_tmpl.into());

            let onmsg_name = crate::v8_utils::v8_string(scope, "onmessage");
            proto.set(onmsg_name.into(), v8::null(scope).into());

            let onerror_name = crate::v8_utils::v8_string(scope, "onerror");
            proto.set(onerror_name.into(), v8::null(scope).into());

            let tag_sym = v8::Symbol::get_to_string_tag(scope);
            let tag_val = crate::v8_utils::v8_string(scope, "Worker");
            proto.set(tag_sym.into(), tag_val.into());

            if let Some(func) = tmpl.get_function(scope) {
                let name_key = crate::v8_utils::v8_string(scope, "Worker");
                global.define_own_property(
                    scope,
                    name_key.into(),
                    func.into(),
                    v8::PropertyAttribute::DONT_ENUM,
                );
            }
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Drain worker-to-main messages from all worker handles.
    /// Deserializes via structured_clone, creates MessageEvent objects,
    /// and dispatches to worker.onmessage callbacks.
    pub fn drain_worker_messages(&mut self) {
        let pending: Vec<(u64, Vec<u8>)> = {
            let state = crate::state::RuntimeState::get(&self.isolate);
            let workers = state.workers.borrow();
            let mut collected = Vec::new();
            for handle in workers.iter() {
                while let Ok(bytes) = handle.rx.try_recv() {
                    collected.push((handle.worker_id, bytes));
                }
                if collected.is_empty() {
                    if let Ok(bytes) = handle.rx.recv_timeout(std::time::Duration::from_millis(100)) {
                        collected.push((handle.worker_id, bytes));
                        while let Ok(bytes) = handle.rx.try_recv() {
                            collected.push((handle.worker_id, bytes));
                        }
                    }
                }
            }
            collected
        };
        if pending.is_empty() {
            return;
        }

        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);

            let state = crate::state::RuntimeState::get(&*scope);
            for (worker_id, bytes) in pending {
                let worker_global = match state.worker_objects.borrow().get(&worker_id) {
                    Some(g) => g.clone(),
                    None => continue,
                };
                let worker_obj = v8::Local::new(scope, &worker_global);

                let data = crate::shims::structured_clone::deserialize_value(scope, context, &bytes);
                let event = v8::Object::new(scope);
                let data_key = crate::v8_utils::v8_string(scope, "data");
                let data_val = data.unwrap_or_else(|| v8::undefined(scope).into());
                let _ = event.set(scope, data_key.into(), data_val);
                let type_key = crate::v8_utils::v8_string(scope, "type");
                let type_val = crate::v8_utils::v8_string(scope, "message");
                let _ = event.set(scope, type_key.into(), type_val.into());
                let tag_sym = v8::Symbol::get_to_string_tag(scope);
                let tag_val = crate::v8_utils::v8_string(scope, "MessageEvent");
                let _ = event.set(scope, tag_sym.into(), tag_val.into());

                let onmsg_key = crate::v8_utils::v8_string(scope, "onmessage");
                if let Some(handler) = worker_obj.get(scope, onmsg_key.into()) {
                    if handler.is_function() {
                        let func: v8::Local<v8::Function> = unsafe { v8::Local::cast_unchecked(handler) };
                        let _ = func.call(scope, worker_obj.into(), &[event.into()]);
                    }
                }
            }
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Install deterministic overrides for Math.random, crypto, and time.
    ///
    /// Called during init if random_seed / crypto_seed / time_freeze are set.
    /// Uses JS-layer override (not V8 native) — simple and effective for our use case.
    /// ChaosVM caching `var R = Math.random` before our override is handled by
    /// installing this BEFORE any user code runs (including tdc.js).
    fn install_deterministic_overrides_from(
        &mut self,
        random_seed: Option<u64>,
        crypto_seed: Option<u64>,
        time_freeze: Option<f64>,
    ) {
        // Math.random seed: xorshift128+ PRNG in JS
        if let Some(seed) = random_seed {
            let js = format!(
                r#"
(function() {{
    // xorshift128+ seeded PRNG (same algorithm as V8's Math.random)
    var s0 = BigInt({seed}) | 1n;  // ensure non-zero
    var s1 = (BigInt({seed}) * 6364136223846793005n + 1442695040888963407n) & 0xFFFFFFFFFFFFFFFFn;
    var MASK = 0xFFFFFFFFFFFFFFFFn;
    Math.random = function random() {{
        var x = s0;
        var y = s1;
        s0 = y;
        x = x ^ ((x << 23n) & MASK);
        x = x ^ (x >> 17n);
        x = x ^ y;
        x = x ^ (y >> 26n);
        s1 = x & MASK;
        // Convert to [0, 1) float: take upper 52 bits
        var combined = ((s0 + s1) & MASK);
        return Number(combined & 0x1FFFFFFFFFFFFFn) / 9007199254740992;
    }};
}})();
"#,
                seed = seed
            );
            self.eval(&js, EvalOpts::default()).ok();
        }

        // time_freeze: override Date.now, performance.now, new Date()
        if let Some(freeze_ms) = time_freeze {
            let js = format!(
                r#"
(function() {{
    var FROZEN = {freeze_ms};
    Date.now = function now() {{ return FROZEN; }};
    var _OrigDate = Date;
    Date = function Date() {{
        if (arguments.length === 0) return new _OrigDate(FROZEN);
        return new (Function.prototype.bind.apply(_OrigDate, [null].concat(Array.from(arguments))))();
    }};
    Date.now = function now() {{ return FROZEN; }};
    Date.parse = _OrigDate.parse;
    Date.UTC = _OrigDate.UTC;
    Date.prototype = _OrigDate.prototype;
    if (typeof performance !== 'undefined') {{
        performance.now = function now() {{ return 0; }};
    }}
}})();
"#,
                freeze_ms = freeze_ms as u64
            );
            self.eval(&js, EvalOpts::default()).ok();
        }

        // crypto_seed: store in RuntimeState for Rust-side random.rs to use
        if let Some(seed) = crypto_seed {
            let state = crate::state::RuntimeState::get(&self.isolate);
            *state.crypto_seed.borrow_mut() = Some(seed);
        }
    }
}

/// Dispatch behavior installation through BCR if callback exists,
/// otherwise fall back to the direct install function.
fn install_behavior_via_bcr(
    scope: &v8::PinScope<'_, '_>,
    global: v8::Local<v8::Object>,
    bcr: &iv8_surface::BehaviorCallbackRegistry,
    installer: &iv8_surface::behavior::BehaviorInstaller,
    fallback: fn(&v8::PinScope<'_, '_>, v8::Local<v8::Object>),
) {
    let _ = bcr; // Reserved for v0.8.31 L2-native injection path
    if let Some(ref install_fn) = *installer.borrow() {
        install_fn(scope, global);
    } else {
        fallback(scope, global);
    }
}

/// Install window.top/self/parent identity references.
/// In top-level browsing context these must all point to window itself.
fn install_window_identity_refs(scope: &v8::PinScope<'_, '_>, global: v8::Local<v8::Object>) {
    let keys = ["top", "self", "parent"];
    for &key in &keys {
        let key_str = crate::v8_utils::v8_string(scope, key);
        global.set(scope, key_str.into(), global.into());
    }
}

/// Build a BehaviorCallbackRegistry with all 15 installers registered as
/// hardcoded wrappers around the install_X functions. This is the existing
/// default path since v0.8.29/30.
fn build_hardcoded_bcr() -> iv8_surface::BehaviorCallbackRegistry {
    let callbacks = iv8_surface::BehaviorCallbackRegistry::new();

    *callbacks.install_atob_btoa.borrow_mut() = Some(Box::new(|scope, global| {
        crate::shims::atob_btoa::install_atob_btoa(scope, global)
    }));
    *callbacks.install_fetch.borrow_mut() = Some(Box::new(|scope, global| {
        crate::network::fetch::install_fetch(scope, global)
    }));
    *callbacks.install_timers.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::timers::install_timer_globals(scope, global)
    }));
    *callbacks.install_console.borrow_mut() = Some(Box::new(|scope, global| {
        crate::shims::console::install_console(scope, global)
    }));
    *callbacks.install_location.borrow_mut() = Some(Box::new(|scope, global| {
        crate::shims::location::install_location(scope, global)
    }));
    *callbacks.install_event_loop.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::binding::install_event_loop_bindings(scope, global)
    }));
    *callbacks.install_page_api.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::page_api::install_page_api(scope, global)
    }));
    *callbacks.install_input_api.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::input_sim::install_input_api(scope, global)
    }));
    *callbacks.install_crypto_random.borrow_mut() = Some(Box::new(|scope, global| {
        crate::crypto::random::install_crypto_random(scope, global)
    }));
    *callbacks.install_subtle_crypto.borrow_mut() = Some(Box::new(|scope, global| {
        crate::crypto::subtle::install_subtle_crypto(scope, global)
    }));
    *callbacks.install_canvas_bindings.borrow_mut() = Some(Box::new(|scope, global| {
        crate::canvas::binding::install_canvas_bindings(scope, global)
    }));
    *callbacks.install_webgl_stubs.borrow_mut() = Some(Box::new(|scope, global| {
        crate::canvas::webgl::install_webgl_stubs(scope, global)
    }));
    *callbacks.install_xhr.borrow_mut() = Some(Box::new(|scope, global| {
        crate::network::xhr::install_xhr(scope, global)
    }));
    *callbacks.install_date_interceptor.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::date_interceptor::install_date_interceptor(scope, global)
    }));
    *callbacks.install_native_env.borrow_mut() = Some(Box::new(|scope, global| {
        crate::shims::native_env::install_native_env(scope, global)
    }));

    callbacks
}

/// Fill the 8 non-parameterized installer slots with hardcoded wrappers.
/// Called after `build_registry` which sets the 7 parameterized slots.
fn fill_hardcoded_remaining(callbacks: &mut iv8_surface::BehaviorCallbackRegistry) {
    *callbacks.install_event_loop.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::binding::install_event_loop_bindings(scope, global)
    }));
    *callbacks.install_page_api.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::page_api::install_page_api(scope, global)
    }));
    *callbacks.install_input_api.borrow_mut() = Some(Box::new(|scope, global| {
        crate::events::input_sim::install_input_api(scope, global)
    }));
    *callbacks.install_subtle_crypto.borrow_mut() = Some(Box::new(|scope, global| {
        crate::crypto::subtle::install_subtle_crypto(scope, global)
    }));
    *callbacks.install_fetch.borrow_mut() = Some(Box::new(|scope, global| {
        crate::network::fetch::install_fetch(scope, global)
    }));
    *callbacks.install_xhr.borrow_mut() = Some(Box::new(|scope, global| {
        crate::network::xhr::install_xhr(scope, global)
    }));
    *callbacks.install_atob_btoa.borrow_mut() = Some(Box::new(|scope, global| {
        crate::shims::atob_btoa::install_atob_btoa(scope, global)
    }));
    *callbacks.install_console.borrow_mut() = Some(Box::new(|scope, global| {
        crate::shims::console::install_console(scope, global)
    }));
}

/// No-op call-as-function handler for the undetectable __iv8__ tool object.
/// V8 requires this when MarkAsUndetectable is set on an ObjectTemplate.
unsafe extern "C" fn undetectable_noop_handler(_info: *const v8::FunctionCallbackInfo) {
    // Returns undefined implicitly (no rv.set call).
}

impl EmbeddedV8Kernel {
    /// Install anti-detection shims (__iv8__ tool object + wrapNative + hookNative + window.chrome).
    pub fn install_undetect_shims(&mut self, skip_native_behaviors: bool) {
        let js_api_name = {
            let state = crate::state::RuntimeState::get(&self.isolate);
            state.js_api_name.clone()
        };

        // 1. Create __iv8__ tool object with MarkAsUndetectable (DontEnum)
        //    This gives [[IsHTMLDDA]] semantics: typeof === 'undefined', == null, falsy
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);

            let templ = v8::ObjectTemplate::new(scope);
            crate::v8_extra::mark_as_undetectable(&templ);
            crate::v8_extra::set_call_as_function_handler(&templ, undetectable_noop_handler, None);
            let tool_obj = templ
                .new_instance(scope)
                .expect("failed to create undetectable __iv8__ instance");

            let key = crate::v8_utils::v8_string(scope, &js_api_name);
            global.define_own_property(
                scope,
                key.into(),
                tool_obj.into(),
                v8::PropertyAttribute::DONT_ENUM,
            );
        }
        unsafe {
            self.isolate.exit();
        }

        // 2. Install wrapNative shim
        let wrap_script = format!(
            "{}({})",
            include_str!("../../../iv8-undetect/src/shims/wrap_native.js"),
            js_api_name
        );
        self.eval(&wrap_script, crate::kernel::EvalOpts::default())
            .ok();

        // 3. Install hookNative shim
        let hook_script = format!(
            "{}({})",
            include_str!("../../../iv8-undetect/src/shims/hook_native.js"),
            js_api_name
        );
        self.eval(&hook_script, crate::kernel::EvalOpts::default())
            .ok();

        // 4. Install window.chrome shim
        let chrome_script = format!(
            "{}({}.wrapNative)",
            include_str!("../../../iv8-undetect/src/shims/window_chrome.js"),
            js_api_name
        );
        self.eval(&chrome_script, crate::kernel::EvalOpts::default())
            .ok();

        // 5. Install native behavior modules (skip when install_browser_surface_init handles them).
        // Tool-object APIs still need a post-creation pass because they attach under __iv8__.
        if skip_native_behaviors {
            unsafe {
                self.isolate.enter();
            }
            {
                v8::scope!(handle_scope, &mut self.isolate);
                let context = v8::Local::new(handle_scope, &self.context);
                v8::scope_with_context!(scope, handle_scope, context);
                let global = context.global(scope);
                crate::events::binding::install_event_loop_bindings(scope, global);
                crate::events::page_api::install_page_api(scope, global);
                crate::events::input_sim::install_input_api(scope, global);
                install_window_identity_refs(scope, global);
            }
            unsafe {
                self.isolate.exit();
            }
        } else {
            unsafe {
                self.isolate.enter();
            }
            {
                v8::scope!(handle_scope, &mut self.isolate);
                let context = v8::Local::new(handle_scope, &self.context);
                v8::scope_with_context!(scope, handle_scope, context);
                let global = context.global(scope);
                crate::events::binding::install_event_loop_bindings(scope, global);
                crate::events::timers::install_timer_globals(scope, global);
                crate::events::date_interceptor::install_date_interceptor(scope, global);
                crate::crypto::random::install_crypto_random(scope, global);
                crate::crypto::subtle::install_subtle_crypto(scope, global);
                crate::canvas::webgl::install_webgl_stubs(scope, global);
                crate::canvas::binding::install_canvas_bindings(scope, global);
                crate::network::fetch::install_fetch(scope, global);
                crate::network::xhr::install_xhr(scope, global);
                crate::shims::atob_btoa::install_atob_btoa(scope, global);
                crate::shims::location::install_location(scope, global);
                crate::shims::console::install_console(scope, global);
                crate::events::page_api::install_page_api(scope, global);
                crate::events::input_sim::install_input_api(scope, global);
            }
            unsafe {
                self.isolate.exit();
            }
        }

        // 6. Install Date constructor shim (JS-level, needs __iv8_now__ to be ready)
        self.eval(
            crate::events::date_interceptor::DATE_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 7. Install WebGL context shim
        self.eval(
            crate::canvas::webgl::WEBGL_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 8. Install XMLHttpRequest class shim
        // Skip when skip_native_behaviors=true: install_xhr (called via BCR in
        // install_browser_surface_init) already eval'd XHR_SHIM_JS. Re-eval
        // would overwrite the constructor and its prototype chain.
        if !skip_native_behaviors {
            self.eval(
                crate::network::xhr::XHR_SHIM_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
        }

        // 9. Install TextEncoder/TextDecoder polyfill
        self.eval(TEXT_ENCODER_SHIM, crate::kernel::EvalOpts::default())
            .ok();

        // 10. Install Event/CustomEvent/MouseEvent/KeyboardEvent/PointerEvent constructors
        self.eval(
            crate::shims::event_constructors::EVENT_CONSTRUCTORS_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 11. Install getBoundingClientRect + getComputedStyle + DOMRect
        //     First inject media preferences from profile env map.
        self.inject_media_prefs();
        self.eval(
            crate::shims::geometry::GEOMETRY_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 12. Install URL + URLSearchParams
        self.eval(
            crate::shims::url::URL_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 12a. Install CSSOM prototype setup (methods/getters on codegen prototypes)
        self.eval(
            crate::shims::cssom::CSSOM_PROTO_SETUP_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 12b. Install CSSOM (CSS parser + CSSStyleSheet/CSSRule population)
        self.eval(
            crate::shims::cssom::CSSOM_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 12b2. Install CSS namespace (CSS.supports, CSS.escape, CSS.cssFloat)
        // Separate from CSSOM_PROTO_SETUP_JS because V8 FunctionTemplate
        // prototypes are non-extensible, causing the IIFE to throw before
        // reaching the CSS namespace section.
        self.eval(
            crate::shims::cssom::CSS_NAMESPACE_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 12b3. Install NamedNodeMap (element.attributes)
        // Separate for same reason as CSS namespace.
        self.eval(
            crate::shims::cssom::NAMED_NODE_MAP_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 12c. Install WindowProperties interface (manual; not in webref IDL)
        self.eval(
            crate::shims::window_properties::WINDOW_PROPERTIES_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 13. Install MessageChannel
        self.eval(
            crate::shims::message_channel::MESSAGE_CHANNEL_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 14. Install localStorage/sessionStorage
        // Seed from shared backend if present, then install JS shim.
        {
            let state = crate::state::RuntimeState::get(&self.isolate);
            let seed_json = {
                let borrow = state.local_storage.borrow();
                borrow
                    .as_ref()
                    .map(|b| b.to_json_object())
                    .unwrap_or_default()
            };
            if !seed_json.is_empty() && seed_json != "{}" {
                let seed_js =
                    format!("window.__iv8LocalSeed = {};", seed_json);
                self.eval(&seed_js, crate::kernel::EvalOpts::default())
                    .ok();
            }
        }
        self.eval(
            crate::shims::storage::STORAGE_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 15. Install navigator.mimeTypes/plugins/connection + history
        self.eval(
            crate::shims::navigator_extras::NAVIGATOR_EXTRAS_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 16 removed — tier1_stubs.js archived in v0.8.27.
        // 1284 IDL templates from install_browser_surface_init provide all constructors.
        // 16b removed — browser_apis.js archived in v0.8.27.
        // 1284 IDL templates + navigator_extras.js cover all API existence stubs.

        // 17. Timezone: process TZ + isolate Redetect (see init_kernel). No JS
        // DateTimeFormat constructor wrap (re-entrancy fatal). Optional
        // resolvedOptions fill only if ICU left timeZone empty.
        {
            let tz = {
                let state = crate::state::RuntimeState::get(&self.isolate);
                state
                    .environment
                    .get_str("timezone")
                    .unwrap_or("UTC")
                    .to_string()
            };
            let tz_esc = tz.replace('\\', "\\\\").replace('\'', "\\'");
            let tz_shim = format!(
                r#"
(function() {{
    var _tz = '{tz}';
    if (typeof Intl === 'undefined' || typeof Intl.DateTimeFormat !== 'function') return;
    var _proto = Intl.DateTimeFormat.prototype;
    if (_proto.__iv8_tz_resolved_v3) return;
    var _origResolved = _proto.resolvedOptions;
    if (typeof _origResolved !== 'function') return;
    _proto.resolvedOptions = function() {{
        var opts = _origResolved.call(this);
        if (opts && (opts.timeZone == null || opts.timeZone === '')) {{
            opts.timeZone = _tz;
        }}
        return opts;
    }};
    try {{ _proto.__iv8_tz_resolved_v3 = true; }} catch (e) {{}}
}})();
"#,
                tz = tz_esc
            );
            self.eval(&tz_shim, crate::kernel::EvalOpts::default()).ok();
        }

        // 18-20. Document + AudioContext + WindowExtras (Window-only, skip in worker mode)
        if !self.worker_mode {
            // 18. Install default empty document so document.* methods are always available
            self.set_document(
                "<!DOCTYPE html><html><head></head><body></body></html>",
                None,
            );

            // 19. Install document properties (cookie, referrer, hidden, visibilityState, DOM methods)
            self.inject_font_prefs();
            self.eval(
                crate::shims::document_props::DOCUMENT_PROPS_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();

            // 19b. Install AudioContext subsystem (extracted from document_props.rs)
            self.inject_audio_prefs();
            self.eval(
                crate::shims::audio_context::AUDIO_CONTEXT_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
        }

        // 19c. Install window properties, global constructors, structuredClone, Blob
        self.inject_feature_flag_prefs();
        self.eval(
            crate::shims::window_extras::WINDOW_EXTRAS_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 20. Install Canvas2D shim (after document.createElement is available)
        self.eval(
            crate::canvas::binding::CANVAS2D_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();
    }

    /// Install DOM FunctionTemplate hierarchy into the isolate.
    /// Called once after kernel creation.
    #[deprecated(
        since = "0.8.31",
        note = "DOM templates are now installed by install_browser_surface_init() via install_dom_constructors(). This function is retained for archival reference only."
    )]
    pub fn install_dom_templates(&mut self) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);

            // Build templates
            let templates = crate::dom::template::build_dom_templates(scope);

            // Install constructor functions on global
            crate::dom::template::install_dom_constructors(scope, global, &templates, false);

            // Store in RuntimeState
            let state = crate::state::RuntimeState::get(&*scope);
            *state.dom_templates.borrow_mut() = Some(templates);
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Install environment fields into the V8 global object.
    /// Called once after kernel creation to populate navigator.*, screen.*, etc.
    /// Phase 1: static value injection (all 393 entries via env_inject)
    /// Must run BEFORE install_browser_surface_init so that native getter
    /// override (Phase 2) can use the codegen EventTarget template.
    pub fn install_environment(&mut self) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);
            // Phase 1: static injection (all 393 dot-path entries)
            crate::env_inject::install_environment(scope, global);
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Inject media preferences from the environment map into the JS context
    /// as `globalThis.__iv8MediaPrefs`. The matchMedia shim reads these values
    /// instead of using hardcoded defaults.
    fn inject_media_prefs(&mut self) {
        let state = RuntimeState::get(&self.isolate);
        let media_fields = [
            "prefers-color-scheme",
            "prefers-contrast",
            "prefers-reduced-motion",
            "prefers-reduced-data",
            "forced-colors",
            "color-gamut",
            "dynamic-range",
            "scripting",
            "update",
            "pointer",
            "hover",
            "any-pointer",
            "any-hover",
            "display-mode",
            "inverted-colors",
            "prefers-reduced-transparency",
        ];
        let mut json_obj = serde_json::Map::new();
        for field in &media_fields {
            let key = format!("media.{}", field);
            let val = state
                .environment
                .get_str(&key)
                .unwrap_or_else(|| match *field {
                    "prefers-color-scheme" => "light",
                    "prefers-contrast" => "no-preference",
                    "prefers-reduced-motion" => "no-preference",
                    "prefers-reduced-data" => "no-preference",
                    "forced-colors" => "none",
                    "color-gamut" => "srgb",
                    "dynamic-range" => "srgb",
                    "scripting" => "enabled",
                    "update" => "fast",
                    "pointer" => "fine",
                    "hover" => "hover",
                    "any-pointer" => "coarse",
                    "any-hover" => "none",
                    "display-mode" => "browser",
                    "inverted-colors" => "none",
                    "prefers-reduced-transparency" => "no-preference",
                    _ => "none",
                });
            json_obj.insert(field.to_string(), serde_json::Value::String(val.into()));
        }
        let json_str = serde_json::to_string(&serde_json::Value::Object(json_obj))
            .unwrap_or_else(|_| "{}".into());
        let js = format!("globalThis.__iv8MediaPrefs = {};", json_str);
        self.eval(&js, crate::kernel::EvalOpts::default()).ok();
    }

    /// Inject audio preferences from the environment map into the JS context
    /// as `globalThis.__iv8AudioPrefs`. The AudioContext shim reads these
    /// values for baseLatency/outputLatency, sampleRate, compressor settings,
    /// and channelData fingerprint seed.
    fn inject_audio_prefs(&mut self) {
        let state = RuntimeState::get(&self.isolate);
        let env = &state.environment;
        let base_latency = env.get_f64("audio.baseLatency").unwrap_or(0.05);
        let output_latency = env.get_f64("audio.outputLatency").unwrap_or(0.0);
        let channel_data_seed = env.get_f64("audio.channelDataSeed").unwrap_or(0.0);
        let sample_rate = env.get_f64("audio.sampleRate").unwrap_or(48000.0);
        let comp_threshold = env.get_f64("audio.compressor.threshold").unwrap_or(-24.0);
        let comp_knee = env.get_f64("audio.compressor.knee").unwrap_or(30.0);
        let comp_ratio = env.get_f64("audio.compressor.ratio").unwrap_or(12.0);
        let comp_attack = env.get_f64("audio.compressor.attack").unwrap_or(0.003);
        let comp_release = env.get_f64("audio.compressor.release").unwrap_or(0.25);
        let comp_reduction = env.get_f64("audio.compressor.reduction").unwrap_or(0.0);

        // channelData may be an array (of floats) or a string (JSON/base64).
        // Pass it through as raw JSON so the JS shim can interpret it.
        let channel_data_json = if let Some(cd) = env.get("audio.channelData") {
            serde_json::to_string(cd).unwrap_or_else(|_| "null".into())
        } else {
            "null".to_string()
        };

        let js = format!(
            "globalThis.__iv8AudioPrefs = {{ baseLatency: {}, outputLatency: {}, channelDataSeed: {}, sampleRate: {}, channelData: {}, compressor: {{ threshold: {}, knee: {}, ratio: {}, attack: {}, release: {}, reduction: {} }} }};",
            base_latency, output_latency, channel_data_seed as i64,
            sample_rate,
            channel_data_json,
            comp_threshold, comp_knee, comp_ratio, comp_attack, comp_release, comp_reduction
        );
        self.eval(&js, crate::kernel::EvalOpts::default()).ok();
    }

    /// Inject font preferences from the environment map into the JS context
    /// as `globalThis.__iv8FontPrefs`. The measureText shim and document.fonts
    /// FontFaceSet read these values for font-aware behavior.
    fn inject_font_prefs(&mut self) {
        let state = RuntimeState::get(&self.isolate);
        let fonts_mode = state
            .environment
            .get_str("fonts.mode")
            .unwrap_or("common")
            .to_string();
        let families_json = state
            .environment
            .get("fonts.families")
            .and_then(|v| v.as_array())
            .map(|arr| {
                let names: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())
            })
            .unwrap_or_else(|| {
                // Default common Windows fonts
                let default_fonts: Vec<&str> = vec![
                    "Arial", "Arial Black", "Arial Narrow", "Calibri", "Cambria",
                    "Cambria Math", "Comic Sans MS", "Consolas", "Courier New",
                    "Ebrima", "Franklin Gothic Medium", "Gabriola", "Gadugi",
                    "Georgia", "Impact", "Javanese Text", "Leelawadee UI",
                    "Lucida Console", "Lucida Sans Unicode", "Malgun Gothic",
                    "MV Boli", "Microsoft Sans Serif", "MingLiU-ExtB",
                    "Mongolian Baiti", "MS Gothic", "Nirmala UI",
                    "Palatino Linotype", "Segoe MDL2 Assets", "Segoe Print",
                    "Segoe Script", "Segoe UI", "Segoe UI Emoji",
                    "Segoe UI Historic", "Segoe UI Symbol", "SimSun",
                    "Sitka Small", "Sylfaen", "Tahoma", "Times New Roman",
                    "Trebuchet MS", "Verdana", "Webdings", "Wingdings",
                ];
                serde_json::to_string(&default_fonts).unwrap_or_else(|_| "[]".into())
            });
        let js = format!(
            "globalThis.__iv8FontPrefs = {{ mode: '{}', families: {} }};",
            fonts_mode, families_json
        );
        self.eval(&js, crate::kernel::EvalOpts::default()).ok();
    }

    /// Inject feature flag overrides from the environment map.
    /// The window_extras.rs shim merges these over the hardcoded defaults.
    fn inject_feature_flag_prefs(&mut self) {
        let state = RuntimeState::get(&self.isolate);
        // Check for feature flags override in env map
        // Format: "featureflags.FencedFrames" = "true"/"false"
        let mut overrides = Vec::new();
        for (key, value) in state.environment.iter() {
            if key.starts_with("featureflags.") {
                let flag_name = &key["featureflags.".len()..];
                let flag_val = match value {
                    serde_json::Value::Bool(b) => *b,
                    serde_json::Value::String(s) => s == "true",
                    _ => continue,
                };
                overrides.push((flag_name.to_string(), flag_val));
            }
        }
        if !overrides.is_empty() {
            let pairs: Vec<String> = overrides
                .iter()
                .map(|(k, v)| format!("{}: {}", k, v))
                .collect();
            let js = format!(
                "globalThis.__iv8FeatureFlagPrefs = {{ {} }};",
                pairs.join(", ")
            );
            self.eval(&js, crate::kernel::EvalOpts::default()).ok();
        }
    }

    /// Install native environment objects (navigator, screen, location)
    /// with native-getter FunctionTemplates. Must run AFTER
    /// install_browser_surface_init so that codegen EventTarget and other
    /// parent templates are available for inheritance.
    pub fn install_native_environment(&mut self) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);
            crate::shims::native_env::install_native_env(scope, global);
        }
        unsafe {
            self.isolate.exit();
        }
        self.fix_prototype_chains();
    }

    /// Fix prototype chains after install_all has registered codegen
    /// FunctionTemplates as globals. native_env and location.rs create
    /// their own FunctionTemplates before install_all runs, resulting in
    /// two different prototype objects per interface. This function uses
    /// V8's Object::set_prototype to link the native_env prototypes to
    /// the codegen prototypes, so instanceof checks work correctly.
    fn fix_prototype_chains(&mut self) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);

            // Helper: get global constructor's .prototype object
            fn get_proto<'s>(scope: &v8::PinScope<'s, '_>, global: v8::Local<'s, v8::Object>, name: &str) -> Option<v8::Local<'s, v8::Object>> {
                let key = crate::v8_utils::v8_string(scope, name);
                let ctor_val = global.get(scope, key.into())?;
                if !ctor_val.is_function() { return None; }
                let ctor: v8::Local<'s, v8::Function> = unsafe { v8::Local::cast_unchecked(ctor_val) };
                let proto_key = crate::v8_utils::v8_string(scope, "prototype");
                let proto_val = ctor.get(scope, proto_key.into())?;
                if !proto_val.is_object() { return None; }
                let proto_obj: v8::Local<'s, v8::Object> = unsafe { v8::Local::cast_unchecked(proto_val) };
                Some(proto_obj)
            }

            // Navigator.prototype.__proto__ = EventTarget.prototype
            if let (Some(nav_proto), Some(et_proto)) = (get_proto(&scope, global, "Navigator"), get_proto(&scope, global, "EventTarget")) {
                let _ = nav_proto.set_prototype(&*scope, et_proto.into());
            }
            // Storage.prototype.__proto__ = EventTarget.prototype
            if let (Some(st_proto), Some(et_proto)) = (get_proto(&scope, global, "Storage"), get_proto(&scope, global, "EventTarget")) {
                let _ = st_proto.set_prototype(&*scope, et_proto.into());
            }
            // XMLHttpRequestEventTarget.prototype.__proto__ = EventTarget.prototype
            if let (Some(xhr_et_proto), Some(et_proto)) = (get_proto(&scope, global, "XMLHttpRequestEventTarget"), get_proto(&scope, global, "EventTarget")) {
                let _ = xhr_et_proto.set_prototype(&*scope, et_proto.into());
            }
            // XMLHttpRequest.prototype.__proto__ = XMLHttpRequestEventTarget.prototype
            if let (Some(xhr_proto), Some(xhr_et_proto)) = (get_proto(&scope, global, "XMLHttpRequest"), get_proto(&scope, global, "XMLHttpRequestEventTarget")) {
                let _ = xhr_proto.set_prototype(&*scope, xhr_et_proto.into());
            }
            // WorkerNavigator.prototype.__proto__ = EventTarget.prototype
            if let (Some(wn_proto), Some(et_proto)) = (get_proto(&scope, global, "WorkerNavigator"), get_proto(&scope, global, "EventTarget")) {
                let _ = wn_proto.set_prototype(&*scope, et_proto.into());
            }
            // Window.prototype.__proto__ = EventTarget.prototype
            if let (Some(win_proto), Some(et_proto)) = (get_proto(&scope, global, "Window"), get_proto(&scope, global, "EventTarget")) {
                let _ = win_proto.set_prototype(&*scope, et_proto.into());
            }
            // globalThis.__proto__ = Window.prototype (so window instanceof Window)
            if let Some(win_proto) = get_proto(&scope, global, "Window") {
                let _ = global.set_prototype(&*scope, win_proto.into());
            }
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Dispose the kernel (explicit cleanup before drop).
    pub fn dispose(&mut self) {
        self.flush_local_storage();
        RuntimeState::get(&self.isolate).mark_disposed();
    }

    /// Flush localStorage JS data back to the shared backend.
    /// Idempotent: safe across double-dispose.
    fn flush_local_storage(&mut self) {
        let backend = {
            let state = RuntimeState::get(&self.isolate);
            if state.is_disposed() {
                return;
            }
            state.local_storage.borrow().clone()
        };
        if let Some(backend) = backend {
            let result =
                self.eval_to_rust_value("window.__iv8DumpLocalStorage()");
            if let crate::convert::RustValue::String(json) = result {
                if let Ok(map) = serde_json::from_str::<
                    std::collections::HashMap<String, String>,
                >(&json)
                {
                    backend.replace_all(map);
                }
            }
        }
    }

    pub fn persist_storage_to_file(
        &mut self,
        path: &std::path::Path,
    ) -> Result<(), IV8Error> {
        let state = RuntimeState::get(&self.isolate);
        let backend = state.local_storage.borrow().clone();
        if let Some(backend) = backend {
            let result =
                self.eval_to_rust_value("window.__iv8DumpLocalStorage()");
            if let crate::convert::RustValue::String(json) = result {
                if let Ok(map) = serde_json::from_str::<
                    std::collections::HashMap<String, String>,
                >(&json)
                {
                    backend.replace_all(map);
                }
            }
            backend
                .save_to_file(path)
                .map_err(|e| IV8Error::Internal(format!("persist_storage: {}", e)))
        } else {
            let store = crate::dom::local_storage::LocalStorageStore::new();
            let result =
                self.eval_to_rust_value("window.__iv8DumpLocalStorage()");
            if let crate::convert::RustValue::String(json) = result {
                if let Ok(map) = serde_json::from_str::<
                    std::collections::HashMap<String, String>,
                >(&json)
                {
                    store.replace_all(map);
                }
            }
            store
                .save_to_file(path)
                .map_err(|e| IV8Error::Internal(format!("persist_storage: {}", e)))
        }
    }

    pub fn load_storage_from_file(
        &mut self,
        path: &std::path::Path,
    ) -> Result<(), IV8Error> {
        let state = RuntimeState::get(&self.isolate);
        let backend = {
            let borrow = state.local_storage.borrow();
            borrow.clone()
        };
        let store = match backend {
            Some(existing) => {
                existing.load_from_file(path).map_err(|e| {
                    IV8Error::Internal(format!("load_storage: {}", e))
                })?;
                existing
            }
            None => {
                let new_store = crate::dom::local_storage::LocalStorageStore::new();
                new_store.load_from_file(path).map_err(|e| {
                    IV8Error::Internal(format!("load_storage: {}", e))
                })?;
                *state.local_storage.borrow_mut() = Some(new_store.clone());
                new_store
            }
        };
        let seed_json = store.to_json_object();
        if !seed_json.is_empty() && seed_json != "{}" {
            let seed_js = format!("window.__iv8LocalSeed = {};", seed_json);
            self.eval(&seed_js, crate::kernel::EvalOpts::default())
                .ok();
            self.eval(
                r#"(function() {
                    if (typeof localStorage !== 'undefined' && window.__iv8LocalSeed) {
                        var data = window.__iv8LocalSeed;
                        localStorage._data = data;
                        localStorage.length = Object.keys(data).length;
                        try { delete window.__iv8LocalSeed; } catch(e) {}
                    }
                })();"#,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
        }
        Ok(())
    }

    /// Install BrowserSurface — default init path since v0.8.26.
    /// 1284 IDL templates + 15 native behaviors + 38 DomTemplate constructors.
    ///
    /// Delegates to the core install path with hardcoded BCR closures.
    pub fn install_browser_surface_init(&mut self, worker_mode: bool) {
        let callbacks = build_hardcoded_bcr();
        self.install_browser_surface_with_callbacks(callbacks, worker_mode);
    }

    /// Install BrowserSurface from a profile-derived BehaviorConfig.
    ///
    /// Builds a BCR from the config, registers the remaining 8 installers
    /// with hardcoded wrappers, and dispatches all 15 via BCR.
    pub fn install_browser_surface_with_config(&mut self, config: Arc<BehaviorConfig>) {
        let mut callbacks = crate::bcr_builder::build_registry(config);
        fill_hardcoded_remaining(&mut callbacks);
        self.install_browser_surface_with_callbacks(callbacks, false);
    }

    /// Core install: DomTemplates -> install_browser_surface ->
    /// install_dom_constructors -> BCR dispatch -> store in state.
    fn install_browser_surface_with_callbacks(
        &mut self,
        callbacks: iv8_surface::BehaviorCallbackRegistry,
        worker_mode: bool,
    ) {
        unsafe {
            self.isolate.enter();
        }
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            let global = context.global(scope);

            match iv8_surface::install_browser_surface(scope, global, &callbacks, worker_mode) {
                Ok(registry) => {
                    let state = RuntimeState::get(&*scope);
                    let codegen_protos =
                        crate::dom::template::capture_codegen_prototypes(scope, global);
                    crate::telemetry::init_codegen_prototypes_captured(codegen_protos.len());
                    let dom_templates = crate::dom::template::build_dom_templates(scope);
                    crate::telemetry::init_dom_templates_built();
                    crate::dom::template::install_dom_constructors(scope, global, &dom_templates, worker_mode);
                    crate::telemetry::init_dom_constructors_installed();
                    crate::dom::template::chain_dom_prototypes(scope, global, &codegen_protos);

                    iv8_surface::generated::install_all::install_named_constructors(scope, global);

                    // Install __iv8OpCallbacks (test: only install, no JS fix)
                    iv8_surface::generated::install_all::install_op_callbacks(scope, global);

                    // Event system
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_event_loop,
                        crate::events::binding::install_event_loop_bindings,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_timers,
                        crate::events::timers::install_timer_globals,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_page_api,
                        crate::events::page_api::install_page_api,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_input_api,
                        crate::events::input_sim::install_input_api,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_date_interceptor,
                        crate::events::date_interceptor::install_date_interceptor,
                    );
                    // Crypto
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_crypto_random,
                        crate::crypto::random::install_crypto_random,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_subtle_crypto,
                        crate::crypto::subtle::install_subtle_crypto,
                    );
                    // Canvas + WebGL
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_canvas_bindings,
                        crate::canvas::binding::install_canvas_bindings,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_webgl_stubs,
                        crate::canvas::webgl::install_webgl_stubs,
                    );
                    // Network
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_fetch,
                        crate::network::fetch::install_fetch,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_xhr,
                        crate::network::xhr::install_xhr,
                    );
                    // Shims
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_atob_btoa,
                        crate::shims::atob_btoa::install_atob_btoa,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_location,
                        crate::shims::location::install_location,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_console,
                        crate::shims::console::install_console,
                    );
                    install_behavior_via_bcr(
                        scope,
                        global,
                        &callbacks,
                        &callbacks.install_native_env,
                        crate::shims::native_env::install_native_env,
                    );

                    // Freeze shim constructor prototypes (non-writable, non-configurable)
                    crate::telemetry::post_hoc_fix_start("FREEZE_SHIM_PROTOTYPES_JS (page_load)");
                    let freeze_js = crate::v8_utils::v8_string(scope,
                        crate::kernel::post_hoc_fixes::FREEZE_SHIM_PROTOTYPES_JS);
                    let ok = v8::Script::compile(scope, freeze_js, None).and_then(|s| s.run(scope)).is_some();
                    crate::telemetry::post_hoc_fix_complete("FREEZE_SHIM_PROTOTYPES_JS (page_load)", ok);

                    // Fix all getter .name properties.
                    crate::telemetry::post_hoc_fix_start("GETTER_NAME_FIX_JS (page_load)");
                    let getter_name_fix = crate::v8_utils::v8_string(scope,
                        crate::kernel::post_hoc_fixes::GETTER_NAME_FIX_JS);
                    let ok = v8::Script::compile(scope, getter_name_fix, None).and_then(|s| s.run(scope)).is_some();
                    crate::telemetry::post_hoc_fix_complete("GETTER_NAME_FIX_JS (page_load)", ok);

                    // CHROME_FIX removed: chrome.runtime owned by window_chrome.js.

                    // R10-4: Fix instanceof for returned objects.
                    // customElements/navigation need correct prototype;
                    // contentWindow needs Window prototype;
                    // childNodes/children need NodeList/HTMLCollection prototype.
                    let instanceof_fix = crate::v8_utils::v8_string(scope, r#"
                        (function() {
                            // customElements: wrap with CustomElementRegistry prototype
                            try {
                                if (typeof CustomElementRegistry !== 'undefined' && typeof customElements !== 'undefined') {
                                    if (!(customElements instanceof CustomElementRegistry)) {
                                        var origCE = customElements;
                                        var ce = Object.create(CustomElementRegistry.prototype);
                                        for (var k in origCE) { ce[k] = origCE[k]; }
                                        try { Object.defineProperty(globalThis, 'customElements', { value: ce, writable: true, configurable: true, enumerable: true }); } catch(e) {}
                                    }
                                }
                            } catch(e) {}

                            // navigation: wrap with Navigation prototype
                            try {
                                if (typeof Navigation !== 'undefined' && typeof navigation !== 'undefined') {
                                    if (!(navigation instanceof Navigation)) {
                                        var origNav = navigation;
                                        var nav = Object.create(Navigation.prototype);
                                        for (var k in origNav) { nav[k] = origNav[k]; }
                                        try { Object.defineProperty(globalThis, 'navigation', { value: nav, writable: true, configurable: true, enumerable: true }); } catch(e) {}
                                    }
                                }
                            } catch(e) {}

                            // childNodes: K-008 — origGet.call(this) fails for V8 accessor.
                            // Don't wrap; leave as V8 accessor (freeze_all_prototypes
                            // skips native code getters). The returned value may be
                            // a plain array without NodeList prototype, but it works
                            // for property access (element.childNodes.length etc.).

                            // children: wrap return value with HTMLCollection prototype
                            // K-008: V8 set_accessor_property getter cannot be called
                            // via .call(). Create HTMLCollection directly from
                            // element's childNodes (filtering element nodes only).
                            try {
                                if (typeof HTMLCollection !== 'undefined' && typeof Element !== 'undefined' && Element.prototype && !Element.prototype.__iv8ChildrenPatched) {
                                    var wrappedChildrenGet = function children() {
                                        // Receiver check
                                        if (this !== globalThis) {
                                            var cur = Object.getPrototypeOf(this);
                                            var valid = false;
                                            for (var k = 0; k < 30; k++) {
                                                if (cur === Element.prototype) { valid = true; break; }
                                                if (!cur) break;
                                                cur = Object.getPrototypeOf(cur);
                                            }
                                            if (!valid) throw new TypeError('Illegal invocation');
                                        }
                                        // K-008: Cannot call original V8 accessor getter via
                                        // .call(). Build HTMLCollection from childNodes
                                        // (property access triggers V8 accessor correctly).
                                        var hc = Object.create(HTMLCollection.prototype);
                                        var idx = 0;
                                        try {
                                            var cn = this.childNodes;
                                            if (cn) {
                                                for (var i = 0; i < cn.length; i++) {
                                                    var node = cn[i];
                                                    if (node && node.nodeType === 1) {
                                                        hc[idx] = node;
                                                        if (node.id) {
                                                            Object.defineProperty(hc, node.id, {
                                                                value: node, enumerable: false, configurable: true, writable: true
                                                            });
                                                        }
                                                        idx++;
                                                    }
                                                }
                                            }
                                        } catch(e) {}
                                        Object.defineProperty(hc, 'length', {
                                            value: idx, writable: true, configurable: true, enumerable: false
                                        });
                                        hc.item = function(i) { return i >= 0 && i < idx ? hc[i] : null; };
                                        hc.namedItem = function(n) { return hc[n] || null; };
                                        if (typeof Symbol !== 'undefined' && Symbol.toStringTag) {
                                            try { Object.defineProperty(hc, Symbol.toStringTag, {
                                                value: 'HTMLCollection', writable: false, configurable: true, enumerable: false
                                            }); } catch(e) {}
                                        }
                                        return hc;
                                    };
                                    try { Object.defineProperty(wrappedChildrenGet, 'name', { value: 'get children' }); } catch(e) {}
                                    try { Object.defineProperty(wrappedChildrenGet, '__iv8_wrapped', { value: true, writable: false, enumerable: false, configurable: false }); } catch(e) {}
                                    Object.defineProperty(Element.prototype, 'children', {
                                        get: wrappedChildrenGet, set: undefined, enumerable: true, configurable: true
                                    });
                                    Object.defineProperty(Element.prototype, '__iv8ChildrenPatched', {
                                        value: true, writable: true, configurable: true, enumerable: false
                                    });
                                }
                            } catch(e) {}
                        })();
                    "#);
                    let _ = v8::Script::compile(scope, instanceof_fix, None).and_then(|s| s.run(scope));

                    // R10-5: Fix descriptor issues.
                    crate::telemetry::post_hoc_fix_start("DESCRIPTOR_FIX_JS (page_load)");
                    let descriptor_fix = crate::v8_utils::v8_string(scope,
                        crate::kernel::post_hoc_fixes::DESCRIPTOR_FIX_JS);
                    let ok = v8::Script::compile(scope, descriptor_fix, None).and_then(|s| s.run(scope)).is_some();
                    crate::telemetry::post_hoc_fix_complete("DESCRIPTOR_FIX_JS (page_load)", ok);

                    *state.dom_templates.borrow_mut() = Some(dom_templates);
                    let count = registry.interface_count();
                    *state.surface_registry.borrow_mut() = Some(registry);
                    *state.behavior_callbacks.borrow_mut() = Some(callbacks);
                    crate::telemetry::init_browser_surface_installed(count);
                }
                Err(e) => {
                    crate::telemetry::init_phase_failed("browser_surface", &e.to_string());
                }
            }
        }
        unsafe {
            self.isolate.exit();
        }
    }

    /// Load an HTML document into the context, making DOM query APIs available.
    /// Parses the HTML, stores the Document in RuntimeState, and installs
    /// document.getElementById / querySelector / querySelectorAll on the global.
    pub fn set_document(&mut self, html: &str, base_url: Option<&str>) {
        let doc = crate::dom::parse_html(html, base_url);

        // Store in RuntimeState as DocRc
        {
            let state = RuntimeState::get(&self.isolate);
            state.set_document(doc);
            state.node_cache.borrow_mut().clear();
            state.attr_cache.borrow_mut().clear();
            state.style_cache.borrow_mut().clear();
        }

        // Install V8 bindings (skip in worker mode — document is Window-only)
        if !self.worker_mode {
            self.with_global_scope(|scope, global| {
                crate::dom::binding::install_document_bindings(scope, global);
            });
            // Instance-own props (cookie/referrer/…) live on the document object.
            // Replacing document via install_document_bindings drops them — re-apply
            // DOCUMENT_PROPS (same as page_load). Tree methods stay on Document.prototype.
            self.eval(
                crate::shims::document_props::DOCUMENT_PROPS_JS,
                crate::kernel::EvalOpts::default(),
            )
            .ok();
        } else {
            // Worker mode: document should not exist on globalThis.
            // Log for debugging.
            crate::telemetry::init_phase_skipped("document_bindings", "worker_mode");
        }
        // NOTE: DOM_NAV_SHIM_JS removed — navigation properties (parentNode, childNodes, etc.)
        // are now native accessors on the ObjectTemplate prototype chain (dom/template.rs).

        // Re-install Canvas2D factory (not prototype methods — RD-20)
        self.eval(
            crate::canvas::binding::CANVAS2D_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();
    }

    /// Full page.load: parse HTML, install DOM, execute inline <script> tags,
    /// fire DOMContentLoaded event.
    pub fn page_load(&mut self, html: &str, base_url: Option<&str>) {
        self.page_load_with_headers(html, base_url, &[])
    }

    /// Load HTML with response headers (for Set-Cookie processing).
    /// headers: slice of (name, value) pairs.
    ///
    /// **Layer C**: classic scripts are driven by
    /// [`crate::dom::StreamingHtmlParser`] (tokenizer Script pause). During a
    /// pause, `document.write` injects into the input stream via
    /// [`crate::dom::stream_write_active`].
    pub fn page_load_with_headers(
        &mut self,
        html: &str,
        base_url: Option<&str>,
        headers: &[(String, String)],
    ) {
        // 1. Layer C: stream parse with Script pauses (shared DocRc via document_shared).
        let mut stream = crate::dom::StreamingHtmlParser::new(base_url);
        unsafe {
            crate::dom::parser::set_active_stream(&mut stream as *mut _);
        }
        let mut pending = html;
        let mut stream_ready = false;
        let mut classic_ran_nids: Vec<crate::dom::NodeId> = Vec::new();
        loop {
            let result = if !pending.is_empty() {
                let r = stream.feed(pending);
                pending = "";
                r
            } else {
                stream.resume()
            };
            match result {
                crate::dom::StreamFeedResult::Script(script_nid) => {
                    {
                        let mut d = stream.document_mut();
                        d.invalidate_tag_index();
                        d.rebuild_id_index();
                    }
                    // Only classic (non-defer/async/module) scripts run at tokenizer pause.
                    let skip_run = {
                        let d = stream.document();
                        let typ = d
                            .get(script_nid)
                            .and_then(|n| n.value().get_attr("type").map(|s| s.to_ascii_lowercase()))
                            .unwrap_or_default();
                        let is_mod = typ.contains("module") || typ.contains("importmap");
                        let is_async = d
                            .get(script_nid)
                            .map(|n| n.value().get_attr("async").is_some())
                            .unwrap_or(false);
                        let is_defer = d
                            .get(script_nid)
                            .map(|n| n.value().get_attr("defer").is_some())
                            .unwrap_or(false);
                        is_mod || is_async || is_defer
                    };
                    if skip_run {
                        continue;
                    }
                    let rc = stream.doc_rc();
                    {
                        let state = RuntimeState::get(&self.isolate);
                        state.set_document_shared(rc);
                    }
                    if !stream_ready {
                        if !self.worker_mode {
                            self.with_global_scope(|scope, global| {
                                crate::dom::binding::install_document_bindings(scope, global);
                            });
                        }
                        self.eval(DOCUMENT_WRITE_SHIM, crate::kernel::EvalOpts::default())
                            .ok();
                        self.eval(
                            crate::shims::document_props::DOCUMENT_PROPS_JS,
                            crate::kernel::EvalOpts::default(),
                        )
                        .ok();
                        self.eval(
                            r#"(function(){ document.__iv8StreamParse = true; })()"#,
                            crate::kernel::EvalOpts::default(),
                        )
                        .ok();
                        self.install_stream_write_bridge();
                        if let Some(url) = base_url {
                            let url_literal =
                                serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into());
                            let _ = self.eval(
                                &format!(
                                    r#"(function(){{try{{var u=new URL({u});location.href=u.href;}}catch(e){{location.href={u};}}}})()"#,
                                    u = url_literal
                                ),
                                crate::kernel::EvalOpts::default(),
                            );
                        }
                        self.eval(
                            "try{document.readyState='loading';}catch(e){}",
                            crate::kernel::EvalOpts::default(),
                        )
                        .ok();
                        for (name, value) in headers {
                            if name.eq_ignore_ascii_case("set-cookie") {
                                let lit =
                                    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
                                let _ = self.eval(
                                    &format!("try{{document.cookie={lit};}}catch(e){{}}"),
                                    crate::kernel::EvalOpts::default(),
                                );
                            }
                        }
                        stream_ready = true;
                    }
                    let (code, src_attr) = {
                        let state = RuntimeState::get(&self.isolate);
                        state
                            .with_document(|d| {
                                let code = d.text_content_of(script_nid);
                                let src = d.get(script_nid).and_then(|n| {
                                    n.value().get_attr("src").map(|s| s.to_string())
                                });
                                (code, src)
                            })
                            .unwrap_or_default()
                    };
                    self.with_global_scope(|scope, _g| {
                        let state = RuntimeState::get(&*scope);
                        if let Some(obj) =
                            crate::dom::template::create_node_object(scope, state, script_nid)
                        {
                            let ctx = scope.get_current_context();
                            let g = ctx.global(scope);
                            let doc_key = crate::v8_utils::v8_string(scope, "document");
                            if let Some(dv) = g.get(scope, doc_key.into()) {
                                if dv.is_object() {
                                    let doc: v8::Local<v8::Object> =
                                        unsafe { v8::Local::cast_unchecked(dv) };
                                    let cs = crate::v8_utils::v8_string(scope, "currentScript");
                                    // Prefer accessor setter path (document_props _currentScript).
                                    let _ = doc.set(scope, cs.into(), obj.into());
                                }
                            }
                        }
                    });
                    // Ensure JS-side _currentScript is set (accessor may be shadowed).
                    let _ = self.eval(
                        r#"(function(){
                          try {
                            var cs = document.currentScript;
                            if (cs) { cs.__iv8StreamRan = true; }
                          } catch (e) {}
                        })()"#,
                        crate::kernel::EvalOpts::default(),
                    );

                    // Fallback only if native bind left currentScript null (identity mismatch).
                    let _ = self.eval(
                        r#"(function(){
                          if (document.currentScript) return;
                          var list = document.getElementsByTagName('script');
                          for (var i = 0; i < list.length; i++) {
                            var s = list[i];
                            if (s.__iv8StreamRan) continue;
                            var typ = (s.getAttribute && s.getAttribute('type')) || '';
                            if (/module|importmap/i.test(typ)) continue;
                            if (s.hasAttribute && (s.hasAttribute('defer') || s.hasAttribute('async'))) continue;
                            try { document.currentScript = s; } catch (e) {}
                            s.__iv8StreamRan = true;
                            break;
                          }
                        })()"#,
                        crate::kernel::EvalOpts::default(),
                    );
                    if let Some(ref src) = src_attr {
                        let resolved = if src.starts_with("http://") || src.starts_with("https://")
                        {
                            src.clone()
                        } else if let Some(base) = base_url {
                            url::Url::parse(base)
                                .ok()
                                .and_then(|b| b.join(src).ok())
                                .map(|u| u.to_string())
                                .unwrap_or_else(|| src.clone())
                        } else {
                            src.clone()
                        };
                        let body = {
                            let state = RuntimeState::get(&self.isolate);
                            state
                                .resource_bundle
                                .borrow()
                                .get(&resolved)
                                .map(|r| String::from_utf8_lossy(&r.body).to_string())
                        };
                        if let Some(src_code) = body {
                            let _ = self.eval(
                                &src_code,
                                crate::kernel::EvalOpts {
                                    source_url: Some(resolved),
                                    ..Default::default()
                                },
                            );
                        }
                    } else if !code.is_empty() {
                        let _ = self.eval(
                            &code,
                            crate::kernel::EvalOpts {
                                source_url: Some("stream-script".into()),
                                ..Default::default()
                            },
                        );
                    }
                    let _ = self.eval(
                        "try{document.currentScript=null;}catch(e){}",
                        crate::kernel::EvalOpts::default(),
                    );
                    classic_ran_nids.push(script_nid);
                }
                crate::dom::StreamFeedResult::NeedMore => {
                    if pending.is_empty() {
                        break;
                    }
                }
                crate::dom::StreamFeedResult::Done => break,
            }
        }
        crate::dom::parser::clear_active_stream();
        // LC-2: keep same DocRc; finish_to_rc rebuilds indices in place.
        let doc_rc = stream.finish_to_rc();
        {
            let state = RuntimeState::get(&self.isolate);
            state.set_document_rc(doc_rc.clone());
        }
        let doc = doc_rc.borrow();

        // 2. Collect script info before storing document (Q081: classic / defer / async).
        struct ScriptInfo {
            node_id: crate::dom::NodeId,
            inline: Option<String>,
            src: Option<String>,
            is_async: bool,
            is_defer: bool,
            /// type=module — run via eval_module after defer.
            is_module: bool,
            /// type=importmap — parsed into esm_import_map, never eval as JS.
            is_importmap: bool,
        }
        let scripts: Vec<ScriptInfo> = doc
            .get_elements_by_tag_name("script")
            .iter()
            .map(|&nid| {
                let inline = doc.text_content_of(nid);
                let node = doc.get(nid);
                let src = node
                    .and_then(|n| n.value().get_attr("src"))
                    .map(|s| s.to_string());
                let type_attr = node
                    .and_then(|n| n.value().get_attr("type"))
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                let is_importmap = type_attr.contains("importmap");
                let is_module = !is_importmap && type_attr.contains("module");
                let is_async = node
                    .map(|n| n.value().get_attr("async").is_some())
                    .unwrap_or(false);
                // HTML: async wins over defer when both present on classic scripts.
                let is_defer = !is_async
                    && !is_module
                    && !is_importmap
                    && node
                        .map(|n| n.value().get_attr("defer").is_some())
                        .unwrap_or(false);
                ScriptInfo {
                    node_id: nid,
                    inline: if inline.is_empty() {
                        None
                    } else {
                        Some(inline)
                    },
                    src,
                    is_async,
                    is_defer,
                    is_module,
                    is_importmap,
                }
            })
            .collect();

        // 3. DocRc already installed via set_document_rc (stream path)
        {
            let state = RuntimeState::get(&self.isolate);
            state.node_cache.borrow_mut().clear();
            state.attr_cache.borrow_mut().clear();
            state.style_cache.borrow_mut().clear();
            // Parse import maps from <script type="importmap"> before module load.
            state.esm_import_map.borrow_mut().clear();
            state.esm_import_scopes.borrow_mut().clear();
            state.esm_module_urls.borrow_mut().clear();
            let _doc_rc = state.document.borrow().clone();
            if let Some(rc) = _doc_rc {
                let d = rc.borrow();
                for &nid in &d.get_elements_by_tag_name("script") {
                    let is_map = d
                        .get(nid)
                        .and_then(|n| n.value().get_attr("type"))
                        .map(|t| t.eq_ignore_ascii_case("importmap"))
                        .unwrap_or(false);
                    if !is_map {
                        continue;
                    }
                    let text = d.text_content_of(nid);
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        let abs_url = |s: &str| -> String {
                            if s.starts_with("http://")
                                || s.starts_with("https://")
                                || s.starts_with("data:")
                            {
                                s.to_string()
                            } else if let Some(base) = base_url {
                                url::Url::parse(base)
                                    .ok()
                                    .and_then(|b| b.join(s).ok())
                                    .map(|u| u.to_string())
                                    .unwrap_or_else(|| s.to_string())
                            } else {
                                s.to_string()
                            }
                        };
                        if let Some(imports) = v.get("imports").and_then(|i| i.as_object()) {
                            let mut map = state.esm_import_map.borrow_mut();
                            for (k, val) in imports {
                                if let Some(s) = val.as_str() {
                                    map.insert(k.clone(), abs_url(s));
                                }
                            }
                        }
                        if let Some(scopes) = v.get("scopes").and_then(|s| s.as_object()) {
                            let mut scope_map = state.esm_import_scopes.borrow_mut();
                            for (scope_key, table_val) in scopes {
                                let scope_abs = abs_url(scope_key);
                                if let Some(table) = table_val.as_object() {
                                    let mut inner = std::collections::HashMap::new();
                                    for (k, val) in table {
                                        if let Some(s) = val.as_str() {
                                            inner.insert(k.clone(), abs_url(s));
                                        }
                                    }
                                    scope_map.insert(scope_abs, inner);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 4. Install DOM V8 bindings
        self.with_global_scope(|scope, global| {
            crate::dom::binding::install_document_bindings(scope, global);
        });

        // 4a. Pre-populate cookie store from Set-Cookie headers
        if !headers.is_empty() {
            let mut js_lines = Vec::new();
            js_lines.push("(function(){var s=window._iv8CookieStore||(window._iv8CookieStore={});".to_string());
            for (name, value) in headers {
                if name.eq_ignore_ascii_case("set-cookie") {
                    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
                    js_lines.push(format!(
                        "(function(v){{var p=v.split(';');var kv=p[0].split('=');if(kv.length<2)return;var n=kv[0].trim();var val=kv.slice(1).join('=').trim();var a={{}};var h=false;for(var i=1;i<p.length;i++){{var at=p[i].trim();var lo=at.toLowerCase();if(lo.indexOf('path=')===0){{a.path=at.substring(5);h=true;}}else if(lo.indexOf('domain=')===0){{a.domain=at.substring(7);h=true;}}else if(lo==='secure'){{a.secure=true;h=true;}}else if(lo==='httponly'){{a.httpOnly=true;h=true;}}}}if(h){{a.v=val;s[n]=a;}}else{{s[n]=val;}}}})('{}');",
                        escaped
                    ));
                }
            }
            js_lines.push("})();".to_string());
            self.eval(&js_lines.join(""), crate::kernel::EvalOpts::default()).ok();
        }

        // 4b. Re-install Canvas2D shim (DOM bindings may have reset HTMLCanvasElement.prototype)
        self.eval(
            crate::canvas::binding::CANVAS2D_SHIM_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 4c. Install document.write workaround shim
        self.eval(DOCUMENT_WRITE_SHIM, crate::kernel::EvalOpts::default())
            .ok();

        // 4d. Re-install document properties (readyState, cookie, etc.)
        // These are reset when install_document_bindings creates a new document object
        self.eval(
            crate::shims::document_props::DOCUMENT_PROPS_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 4d2. Re-install AudioContext subsystem
        self.eval(
            crate::shims::audio_context::AUDIO_CONTEXT_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 4d3. Re-install window properties, global constructors, structuredClone, Blob
        self.eval(
            crate::shims::window_extras::WINDOW_EXTRAS_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 4e. Update location.href if base_url is provided
        if let Some(url) = base_url {
            let url_literal = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".to_string());
            let update_location = format!(
                r#"
(function() {{
    try {{
        var u = new URL({url});
        location.href = u.href;
        location.origin = u.origin;
        location.protocol = u.protocol;
        location.host = u.host;
        location.hostname = u.hostname;
        location.port = u.port;
        location.pathname = u.pathname;
        location.search = u.search;
        location.hash = u.hash;
    }} catch(e) {{
        location.href = {url};
    }}
}})();
"#,
                url = url_literal
            );
            self.eval(&update_location, crate::kernel::EvalOpts::default())
                .ok();
        }

        // 4f. Q080: enter loading before script execution (blank doc starts complete).
        {
            let state = RuntimeState::get(&self.isolate);
            let _doc_rc = state.document.borrow().clone();
            if let Some(rc) = _doc_rc {
                let doc = rc.borrow();
                doc.set_ready_state(crate::dom::node::DocumentReadyState::Loading);
            }
        }
        self.eval(
            "try { document.readyState = 'loading'; } catch(e) {}",
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 5. Execute scripts (Q081 offline model after full parse):
        //    classic → async (doc order) → interactive → defer → DCL → complete → load.
        // Bind document.currentScript so parse-time document.write inserts after the
        // running script element (WHATWG-ish insertion point).
        let bind_current_script = |kernel: &mut Self, node_id: crate::dom::NodeId| {
            kernel.with_global_scope(|scope, _global| {
                let state = RuntimeState::get(&*scope);
                if let Some(obj) = crate::dom::template::create_node_object(scope, state, node_id) {
                    let ctx = scope.get_current_context();
                    let g = ctx.global(scope);
                    let doc_key = crate::v8_utils::v8_string(scope, "document");
                    if let Some(doc_val) = g.get(scope, doc_key.into()) {
                        if doc_val.is_object() {
                            let doc: v8::Local<v8::Object> =
                                unsafe { v8::Local::cast_unchecked(doc_val) };
                            let cs_key = crate::v8_utils::v8_string(scope, "currentScript");
                            let _ = doc.set(scope, cs_key.into(), obj.into());
                        }
                    }
                }
            });
        };
        let clear_current_script = |kernel: &mut Self| {
            let _ = kernel.eval(
                r#"try {
                  document.currentScript = null;
                  // Remove any residual write markers from this script turn
                  var marks = document.querySelectorAll('[data-iv8-write]');
                  for (var i = marks.length - 1; i >= 0; i--) {
                    if (marks[i].parentNode) marks[i].parentNode.removeChild(marks[i]);
                  }
                } catch(e) {}"#,
                crate::kernel::EvalOpts::default(),
            );
        };
        let run_one_script = |kernel: &mut Self, i: usize, script: &ScriptInfo| {
            bind_current_script(kernel, script.node_id);
            if let Some(ref src) = script.src {
                let resolved_url = if src.starts_with("http://") || src.starts_with("https://") {
                    src.clone()
                } else if let Some(base) = base_url {
                    if let Ok(base_url_parsed) = url::Url::parse(base) {
                        base_url_parsed
                            .join(src)
                            .map(|u| u.to_string())
                            .unwrap_or_else(|_| src.clone())
                    } else {
                        src.clone()
                    }
                } else {
                    src.clone()
                };

                let script_src = {
                    let state = RuntimeState::get(&kernel.isolate);
                    let bundle = state.resource_bundle.borrow();
                    bundle
                        .get(&resolved_url)
                        .map(|r| String::from_utf8_lossy(&r.body).to_string())
                };

                if let Some(src_code) = script_src {
                    let opts = crate::kernel::EvalOpts {
                        source_url: Some(resolved_url),
                        line_offset: 0,
                        column_offset: 0,
                    };
                    if let Err(e) = kernel.eval(&src_code, opts) {
                        crate::telemetry::eval_error(&format!(
                            "external script {} error: {:?}",
                            i, e
                        ));
                    }
                }
            }

            if let Some(ref inline_src) = script.inline {
                let opts = crate::kernel::EvalOpts {
                    source_url: Some(format!("inline-script-{}", i)),
                    line_offset: 0,
                    column_offset: 0,
                };
                if let Err(e) = kernel.eval(inline_src, opts) {
                    crate::telemetry::eval_error(&format!("inline script {} error: {:?}", i, e));
                }
            }
            clear_current_script(kernel);
        };

        // K-ESM-LOADER: type=module scripts after classic? HTML: modules deferred-like.
        // Offline model: classic → async → interactive → defer → modules → DCL.
        for (i, script) in scripts.iter().enumerate() {
            if script.is_module || script.is_importmap {
                continue;
            }
            // Layer C: classic scripts already executed at tokenizer Script pauses.
            if !script.is_async && !script.is_defer {
                if classic_ran_nids.iter().any(|&n| n == script.node_id) {
                    continue;
                }
                run_one_script(self, i, script);
            }
        }
        for (i, script) in scripts.iter().enumerate() {
            if script.is_module || script.is_importmap {
                continue;
            }
            if script.is_async {
                run_one_script(self, i, script);
            }
        }

        // 6. readyState → interactive (+ readystatechange via JS setter)
        {
            let state = RuntimeState::get(&self.isolate);
            let _doc_rc = state.document.borrow().clone();
            if let Some(rc) = _doc_rc {
                let doc = rc.borrow();
                doc.set_ready_state(crate::dom::node::DocumentReadyState::Interactive);
            }
        }
        self.eval(
            "try { document.readyState = 'interactive'; } catch(e) {}",
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 6b. deferred scripts (document order) before DOMContentLoaded
        for (i, script) in scripts.iter().enumerate() {
            if script.is_module || script.is_importmap {
                continue;
            }
            if script.is_defer {
                run_one_script(self, i, script);
            }
        }

        // 6c. ES modules (type=module) via eval_module — after defer, before DCL.
        for (i, script) in scripts.iter().enumerate() {
            if !script.is_module {
                continue;
            }
            let code = if let Some(ref src) = script.src {
                let resolved_url = if src.starts_with("http://") || src.starts_with("https://") {
                    src.clone()
                } else if let Some(base) = base_url {
                    url::Url::parse(base)
                        .ok()
                        .and_then(|b| b.join(src).ok())
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| src.clone())
                } else {
                    src.clone()
                };
                let state = RuntimeState::get(&self.isolate);
                let bundle = state.resource_bundle.borrow();
                bundle
                    .get(&resolved_url)
                    .map(|r| String::from_utf8_lossy(&r.body).to_string())
            } else {
                script.inline.clone()
            };
            if let Some(code) = code {
                let name = script
                    .src
                    .clone()
                    .unwrap_or_else(|| format!("inline-module-{}", i));
                if let Err(e) = self.eval_module(&code, Some(&name), EvalOpts::default()) {
                    crate::telemetry::eval_error(&format!("module script {} error: {:?}", i, e));
                }
            }
        }

        // 7. DOMContentLoaded on document
        self.with_global_scope(|scope, _global| {
            let state = RuntimeState::get(&*scope);
            let _doc_rc = state.document.borrow().clone();
            if let Some(rc) = _doc_rc {
                let document = rc.borrow();
                let root_id = document.root_id();
                let registry = &state.event_listeners;
                crate::events::target::dispatch_event(
                    scope,
                    registry,
                    &*document,
                    root_id,
                    "DOMContentLoaded",
                    false,
                );
            }
        });

        // 8. readyState → complete
        {
            let state = RuntimeState::get(&self.isolate);
            let _doc_rc = state.document.borrow().clone();
            if let Some(rc) = _doc_rc {
                let doc = rc.borrow();
                doc.set_ready_state(crate::dom::node::DocumentReadyState::Complete);
            }
        }
        self.eval(
            "try { document.readyState = 'complete'; } catch(e) {}",
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 9. load on document root and window (Q080)
        self.with_global_scope(|scope, _global| {
            let state = RuntimeState::get(&*scope);
            let _doc_rc = state.document.borrow().clone();
            if let Some(rc) = _doc_rc {
                let document = rc.borrow();
                let root_id = document.root_id();
                let registry = &state.event_listeners;
                crate::events::target::dispatch_event(
                    scope,
                    registry,
                    &*document,
                    root_id,
                    "load",
                    false,
                );
            }
        });
        self.eval(
            r#"(function(){
              try {
                var ev = new Event('load');
                window.dispatchEvent(ev);
              } catch(e) {}
            })()"#,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 9b. Re-install cookie accessor after all scripts executed.
        // Inline scripts may have interfered with the cookie accessor via
        // Object.defineProperty. Only re-install cookie (not full
        // DOCUMENT_PROPS_JS) to avoid Intl/Date lastModified getter
        // re-entrancy OOM in callback contexts.
        self.eval(
            crate::shims::document_props::COOKIE_REINSTALL_JS,
            crate::kernel::EvalOpts::default(),
        )
        .ok();

        // 9c. Re-apply Symbol.toStringTag fix after shim re-eval.
        // page_load re-evals AUDIO_CONTEXT_JS / WINDOW_EXTRAS_JS which
        // replace globalThis constructors, discarding toStringTag installed
        // during freeze_all_prototypes. Re-apply here.
        crate::telemetry::post_hoc_fix_start("TO_STRING_TAG_FIX_JS (page_load re-apply)");
        let _ok = self.eval(
            crate::kernel::post_hoc_fixes::TO_STRING_TAG_FIX_JS,
            crate::kernel::EvalOpts::default(),
        ).is_ok();
        crate::telemetry::post_hoc_fix_complete("TO_STRING_TAG_FIX_JS (page_load re-apply)", _ok);

        // 10. Drain microtasks
        self.drain_microtasks();
    }

    /// Add a resource to the bundle (for offline fetch/XHR).
    pub fn add_resource(
        &self,
        url: &str,
        body: Vec<u8>,
        status: u16,
        headers: Option<std::collections::HashMap<String, String>>,
    ) {
        let state = RuntimeState::get(&self.isolate);
        state
            .resource_bundle
            .borrow_mut()
            .add_raw(url, body, status, headers);
    }

    /// Set a network handler for fetch/XHR fallback.
    /// Called when URL is not in ResourceBundle.
    pub fn set_network_handler(&self, handler: crate::state::NetworkHandler) {
        let state = RuntimeState::get(&self.isolate);
        *state.network_handler.borrow_mut() = Some(handler);
    }

    /// Clear the network handler.
    pub fn clear_network_handler(&self) {
        let state = RuntimeState::get(&self.isolate);
        *state.network_handler.borrow_mut() = None;
    }

    /// Start the V8 Inspector (CDP WebSocket server).
    /// Returns the DevTools URL to open in Chrome.
    pub fn start_inspector(
        &mut self,
        port: u16,
        watch_apis: Vec<String>,
        enable_console: bool,
    ) -> Result<String, String> {
        let config = crate::inspector::session::InspectorConfig {
            port,
            watch_apis,
            enable_console,
        };

        let mut session = crate::inspector::session::InspectorSession::new(config)
            .map_err(|e| format!("failed to start DevTools server on port {}: {}", port, e))?;

        // Initialize inspector: create V8Inspector + session
        // Must be done with isolate entered but without an active scope
        unsafe {
            self.isolate.enter();
        }

        // Step 1: Create inspector (needs &mut Isolate, no scope)
        let client = v8::inspector::V8InspectorClient::new(Box::new(
            crate::inspector::session::InspectorClientImpl::new(session.channel_state.clone()),
        ));
        let inspector = v8::inspector::V8Inspector::create(&mut self.isolate, client);

        // Step 2: Register context (needs a scope to get Local<Context>)
        {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            let context_name = v8::inspector::StringView::from(b"iv8-rs" as &[u8]);
            let aux_data = v8::inspector::StringView::from(b"{}" as &[u8]);
            inspector.context_created(context, 1, context_name, aux_data);
        }

        // Step 3: Create session channel + session
        let channel = v8::inspector::Channel::new(Box::new(
            crate::inspector::session::InspectorChannelImpl::new(session.channel_state.clone()),
        ));
        let state_str = v8::inspector::StringView::from(b"{}" as &[u8]);
        let v8_session = inspector.connect(
            1,
            channel,
            state_str,
            v8::inspector::V8InspectorClientTrustLevel::FullyTrusted,
        );

        session.set_inspector(inspector, v8_session);

        unsafe {
            self.isolate.exit();
        }

        let devtools_url = session.devtools_url.clone();

        // Install vdebugger
        let vdebugger_js = crate::inspector::session::InspectorSession::vdebugger_js().to_string();
        self.eval(&vdebugger_js, crate::kernel::EvalOpts::default())
            .ok();

        // Install watch_apis
        if let Some(watch_js) = session.watch_apis_js() {
            self.eval(&watch_js, crate::kernel::EvalOpts::default())
                .ok();
        }

        // Store session in RuntimeState
        let state = RuntimeState::get(&self.isolate);
        let channel_state = {
            // Clone channel_state before moving session
            let cs = session.channel_state.clone();
            *state.inspector_session.borrow_mut() = Some(session);
            cs
        };

        // Initialize CDP programmatic client
        *state.cdp_client.borrow_mut() = Some(crate::inspector::CdpClient::new(channel_state));

        Ok(devtools_url)
    }

    /// Process pending CDP messages (call periodically when inspector is active).
    pub fn process_inspector_messages(&mut self) {
        let state = RuntimeState::get(&self.isolate);
        let mut session = state.inspector_session.borrow_mut();
        if let Some(ref mut s) = *session {
            s.process_messages();
        }
    }

    /// Wait for DevTools to connect.
    pub fn wait_for_devtools(&self, timeout_ms: u64) {
        let state = RuntimeState::get(&self.isolate);
        let session = state.inspector_session.borrow();
        if let Some(ref s) = *session {
            s.wait_for_connection(timeout_ms);
        }
    }

    // ─── CDP Programmatic API (v0.3 M15) ─────────────────────────────────────

    /// Set a breakpoint by URL. Returns breakpoint_id or error.
    pub fn cdp_set_breakpoint(
        &mut self,
        url: &str,
        line: u32,
        column: Option<u32>,
        condition: Option<&str>,
    ) -> Result<String, String> {
        // V8 Inspector requires the isolate to be entered.
        unsafe {
            self.isolate.enter();
        }
        let result = self.cdp_set_breakpoint_inner(url, line, column, condition);
        unsafe {
            self.isolate.exit();
        }
        result
    }

    fn cdp_set_breakpoint_inner(
        &mut self,
        url: &str,
        line: u32,
        column: Option<u32>,
        condition: Option<&str>,
    ) -> Result<String, String> {
        let state = RuntimeState::get(&self.isolate);
        let session_guard = state.inspector_session.borrow();
        let session = session_guard
            .as_ref()
            .and_then(|s| s.session_ref())
            .ok_or_else(|| "Inspector not started. Call with_devtools() first.".to_string())?;
        let mut cdp = state.cdp_client.borrow_mut();
        let cdp = cdp
            .as_mut()
            .ok_or_else(|| "CDP client not initialized.".to_string())?;
        cdp.ensure_debugger_enabled(session);
        cdp.set_breakpoint_by_url(session, url, line, column, condition)
    }

    /// Remove a breakpoint by id.
    pub fn cdp_remove_breakpoint(&mut self, breakpoint_id: &str) -> Result<(), String> {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            let state = RuntimeState::get(&self.isolate);
            let session_guard = state.inspector_session.borrow();
            let session = session_guard
                .as_ref()
                .and_then(|s| s.session_ref())
                .ok_or_else(|| "Inspector not started.".to_string())?;
            let cdp = state.cdp_client.borrow();
            let cdp = cdp.as_ref().ok_or("CDP client not initialized.")?;
            cdp.remove_breakpoint(session, breakpoint_id)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Evaluate expression on a call frame while paused.
    pub fn cdp_evaluate_on_frame(
        &mut self,
        call_frame_id: &str,
        expression: &str,
    ) -> Result<serde_json::Value, String> {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            let state = RuntimeState::get(&self.isolate);
            let session_guard = state.inspector_session.borrow();
            let session = session_guard
                .as_ref()
                .and_then(|s| s.session_ref())
                .ok_or_else(|| "Inspector not started.".to_string())?;
            let cdp = state.cdp_client.borrow();
            let cdp = cdp.as_ref().ok_or("CDP client not initialized.")?;
            cdp.evaluate_on_call_frame(session, call_frame_id, expression)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Resume execution (after pause).
    pub fn cdp_resume(&mut self) -> Result<(), String> {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            let state = RuntimeState::get(&self.isolate);
            let session_guard = state.inspector_session.borrow();
            let session = session_guard
                .as_ref()
                .and_then(|s| s.session_ref())
                .ok_or_else(|| "Inspector not started.".to_string())?;
            let cdp = state.cdp_client.borrow();
            let cdp = cdp.as_ref().ok_or("CDP client not initialized.")?;
            cdp.resume(session)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Step over (after pause).
    pub fn cdp_step_over(&mut self) -> Result<(), String> {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            let state = RuntimeState::get(&self.isolate);
            let session_guard = state.inspector_session.borrow();
            let session = session_guard
                .as_ref()
                .and_then(|s| s.session_ref())
                .ok_or_else(|| "Inspector not started.".to_string())?;
            let cdp = state.cdp_client.borrow();
            let cdp = cdp.as_ref().ok_or("CDP client not initialized.")?;
            cdp.step_over(session)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Step into (after pause).
    pub fn cdp_step_into(&mut self) -> Result<(), String> {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            let state = RuntimeState::get(&self.isolate);
            let session_guard = state.inspector_session.borrow();
            let session = session_guard
                .as_ref()
                .and_then(|s| s.session_ref())
                .ok_or_else(|| "Inspector not started.".to_string())?;
            let cdp = state.cdp_client.borrow();
            let cdp = cdp.as_ref().ok_or("CDP client not initialized.")?;
            cdp.step_into(session)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Step out (exit current function, return to caller).
    pub fn cdp_step_out(&mut self) -> Result<(), String> {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            let state = RuntimeState::get(&self.isolate);
            let session_guard = state.inspector_session.borrow();
            let session = session_guard
                .as_ref()
                .and_then(|s| s.session_ref())
                .ok_or_else(|| "Inspector not started.".to_string())?;
            let cdp = state.cdp_client.borrow();
            let cdp = cdp.as_ref().ok_or("CDP client not initialized.")?;
            cdp.step_out(session)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Get call frames from last Debugger.paused event.
    pub fn cdp_get_call_frames(&self) -> Option<serde_json::Value> {
        let state = RuntimeState::get(&self.isolate);
        let cdp = state.cdp_client.borrow();
        cdp.as_ref().and_then(|c| c.get_call_frames().cloned())
    }

    /// Get properties of a remote object (scope variable enumeration).
    pub fn cdp_get_properties(
        &mut self,
        object_id: &str,
        own_properties: bool,
    ) -> Result<serde_json::Value, String> {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            let state = RuntimeState::get(&self.isolate);
            let session_guard = state.inspector_session.borrow();
            let session = session_guard
                .as_ref()
                .and_then(|s| s.session_ref())
                .ok_or_else(|| "Inspector not started.".to_string())?;
            let mut cdp = state.cdp_client.borrow_mut();
            let cdp = cdp.as_mut().ok_or("CDP client not initialized.")?;
            cdp.get_properties(session, object_id, own_properties)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }

    /// Process CDP events (check for paused/resumed).
    pub fn cdp_process_events(&mut self) -> bool {
        let state = RuntimeState::get(&self.isolate);
        let mut cdp = state.cdp_client.borrow_mut();
        if let Some(ref mut c) = *cdp {
            c.process_events()
        } else {
            false
        }
    }

    /// Convenience: eval + convert to RustValue in one call.
    /// Used by tests and by the Python binding layer.
    pub fn eval_to_rust_value(&mut self, source: &str) -> crate::convert::RustValue {
        use crate::convert::RustValue;

        let global = match self.eval(source, crate::kernel::EvalOpts::default()) {
            Ok(g) => g,
            Err(_) => return RustValue::Null,
        };

        self.global_to_rust_value(&global)
    }

    /// Evaluate a JavaScript module (ESM) using v8::Module API.
    ///
    /// Compiles the source as an ES module, instantiates it with a
    /// minimal resolve callback, evaluates it, and runs microtask
    /// checkpoint for top-level await support.
    ///
    /// Returns the module namespace object.
    pub fn eval_module(
        &mut self,
        source: &str,
        specifier: Option<&str>,
        _opts: EvalOpts,
    ) -> Result<v8::Global<v8::Value>, IV8Error> {
        self.assert_thread();

        // Enter isolate
        unsafe {
            self.isolate.enter();
        }

        let result = (|| -> Result<v8::Global<v8::Value>, IV8Error> {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);

            let name = specifier.unwrap_or("<module>");
            let source_str = v8::String::new(scope, source)
                .ok_or_else(|| IV8Error::Internal("failed to create V8 source string".into()))?;

            let origin = v8::ScriptOrigin::new(
                scope,
                v8::String::new(scope, name)
                    .unwrap_or_else(|| v8::String::empty(scope))
                    .into(),
                0,
                0,
                true,
                0,
                None,
                false,
                false,
                true,
                None,
            );

            let mut source = v8::script_compiler::Source::new(source_str, Some(&origin));

            let module = v8::script_compiler::compile_module(scope, &mut source)
                .ok_or_else(|| IV8Error::Internal("module compilation failed".into()))?;

            {
                let state = RuntimeState::get(&*scope);
                let hash = module.get_identity_hash().get();
                state
                    .esm_module_urls
                    .borrow_mut()
                    .insert(hash, name.to_string());
            }

            // K-ESM-LOADER: relative + importmap + ResourceBundle resolve.
            let instantiated = module.instantiate_module(scope, resolve_module_callback);

            if instantiated != Some(true) {
                return Err(IV8Error::Internal("module instantiation failed".into()));
            }

            let _result = module
                .evaluate(scope)
                .ok_or_else(|| IV8Error::Internal("module evaluation failed".into()))?;

            // Prefer namespace for ESM consumers (matches import() resolution).
            let ns = module.get_module_namespace();
            Ok(v8::Global::new(scope, ns))
        })();

        // Microtask checkpoint after scope exit (avoids double borrow)
        self.isolate.perform_microtask_checkpoint();

        // Exit isolate
        unsafe {
            self.isolate.exit();
        }

        result
    }

    /// Eval and if the result is a Promise, await it by draining the event loop.
    /// Returns the resolved value. Rejections become IV8Error::Js and timeouts
    /// become IV8Error::Terminated.
    pub fn eval_await(
        &mut self,
        source: &str,
        max_ticks: u32,
    ) -> Result<v8::Global<v8::Value>, crate::error::IV8Error> {
        let global = self.eval(source, crate::kernel::EvalOpts::default())?;

        // Check if result is a Promise
        let is_promise = {
            unsafe {
                self.isolate.enter();
            }
            let result = {
                v8::scope!(handle_scope, &mut self.isolate);
                let context = v8::Local::new(handle_scope, &self.context);
                v8::scope_with_context!(scope, handle_scope, context);
                let local = v8::Local::new(scope, &global);
                local.is_promise()
            };
            unsafe {
                self.isolate.exit();
            }
            result
        };

        if !is_promise {
            return Ok(global);
        }

        // Use JS to attach .then/.catch and store the result
        let settle_script = r#"
(function(__promise__) {
    var __status__ = 'pending';
    var __result__ = undefined;
    var __error_name__ = 'Error';
    var __error_message__ = '';
    var __error_stack__ = '';
    __promise__.then(function(v) {
        __status__ = 'fulfilled';
        __result__ = v;
    }).catch(function(e) {
        __status__ = 'rejected';
        __error_name__ = e && e.name ? String(e.name) : 'Error';
        __error_message__ = e && e.message != null ? String(e.message) : String(e);
        __error_stack__ = e && e.stack ? String(e.stack) : '';
    });
    return {
        status: function() { return __status__; },
        result: function() { return __result__; },
        errorName: function() { return __error_name__; },
        errorMessage: function() { return __error_message__; },
        errorStack: function() { return __error_stack__; }
    };
})
"#;

        unsafe {
            self.isolate.enter();
        }
        let tracker = {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            v8::tc_scope!(tc, scope);

            let promise_local = v8::Local::new(tc, &global);
            let fn_src = crate::v8_utils::v8_string(tc, settle_script);
            let script = v8::Script::compile(tc, fn_src, None).expect("compile");
            let fn_val = script.run(tc).expect("run");
            let func: v8::Local<v8::Function> = unsafe { v8::Local::cast_unchecked(fn_val) };
            let undefined = v8::undefined(tc);
            let tracker = func
                .call(tc, undefined.into(), &[promise_local])
                .expect("call");
            v8::Global::new(tc, tracker)
        };
        unsafe {
            self.isolate.exit();
        }

        // Drain microtasks + macrotasks until settled or max_ticks
        for _ in 0..max_ticks {
            self.drain_microtasks();

            // Check settlement status
            let status = {
                unsafe {
                    self.isolate.enter();
                }
                let result = {
                    v8::scope!(handle_scope, &mut self.isolate);
                    let context = v8::Local::new(handle_scope, &self.context);
                    v8::scope_with_context!(scope, handle_scope, context);
                    v8::tc_scope!(tc, scope);
                    let tracker_local = v8::Local::new(tc, &tracker);
                    let tracker_obj: v8::Local<v8::Object> =
                        unsafe { v8::Local::cast_unchecked(tracker_local) };
                    let status_key = crate::v8_utils::v8_string(tc, "status");
                    if let Some(status_fn) = tracker_obj.get(tc, status_key.into()) {
                        if status_fn.is_function() {
                            let func: v8::Local<v8::Function> =
                                unsafe { v8::Local::cast_unchecked(status_fn) };
                            let undefined = v8::undefined(tc);
                            if let Some(result) = func.call(tc, undefined.into(), &[]) {
                                result.to_rust_string_lossy(tc)
                            } else {
                                "pending".to_string()
                            }
                        } else {
                            "pending".to_string()
                        }
                    } else {
                        "pending".to_string()
                    }
                };
                unsafe {
                    self.isolate.exit();
                }
                result
            };

            if status == "fulfilled" {
                // Extract the result
                unsafe {
                    self.isolate.enter();
                }
                let result = {
                    v8::scope!(handle_scope, &mut self.isolate);
                    let context = v8::Local::new(handle_scope, &self.context);
                    v8::scope_with_context!(scope, handle_scope, context);
                    v8::tc_scope!(tc, scope);
                    let tracker_local = v8::Local::new(tc, &tracker);
                    let tracker_obj: v8::Local<v8::Object> =
                        unsafe { v8::Local::cast_unchecked(tracker_local) };
                    let result_key = crate::v8_utils::v8_string(tc, "result");
                    if let Some(result_fn) = tracker_obj.get(tc, result_key.into()) {
                        if result_fn.is_function() {
                            let func: v8::Local<v8::Function> =
                                unsafe { v8::Local::cast_unchecked(result_fn) };
                            let undefined = v8::undefined(tc);
                            if let Some(val) = func.call(tc, undefined.into(), &[]) {
                                v8::Global::new(tc, val)
                            } else {
                                let undef: v8::Local<v8::Value> = v8::undefined(tc).into();
                                v8::Global::new(tc, undef)
                            }
                        } else {
                            let undef: v8::Local<v8::Value> = v8::undefined(tc).into();
                            v8::Global::new(tc, undef)
                        }
                    } else {
                        let undef: v8::Local<v8::Value> = v8::undefined(tc).into();
                        v8::Global::new(tc, undef)
                    }
                };
                unsafe {
                    self.isolate.exit();
                }
                return Ok(result);
            } else if status == "rejected" {
                unsafe {
                    self.isolate.enter();
                }
                let (name, message, stack) = {
                    v8::scope!(handle_scope, &mut self.isolate);
                    let context = v8::Local::new(handle_scope, &self.context);
                    v8::scope_with_context!(scope, handle_scope, context);
                    v8::tc_scope!(tc, scope);
                    let tracker_local = v8::Local::new(tc, &tracker);
                    let tracker_obj: v8::Local<v8::Object> =
                        unsafe { v8::Local::cast_unchecked(tracker_local) };
                    fn call_tracker_string<'s>(
                        tc: &mut v8::PinScope<'s, '_>,
                        tracker_obj: v8::Local<'s, v8::Object>,
                        key: &str,
                    ) -> String {
                        let key = crate::v8_utils::v8_string(tc, key);
                        if let Some(value) = tracker_obj.get(tc, key.into()) {
                            if value.is_function() {
                                let func: v8::Local<v8::Function> =
                                    unsafe { v8::Local::cast_unchecked(value) };
                                let undefined = v8::undefined(tc);
                                if let Some(result) = func.call(tc, undefined.into(), &[]) {
                                    return result.to_rust_string_lossy(tc);
                                }
                            }
                        }
                        String::new()
                    }
                    (
                        call_tracker_string(tc, tracker_obj, "errorName"),
                        call_tracker_string(tc, tracker_obj, "errorMessage"),
                        call_tracker_string(tc, tracker_obj, "errorStack"),
                    )
                };
                unsafe {
                    self.isolate.exit();
                }
                return Err(crate::error::IV8Error::Js {
                    name: if name.is_empty() {
                        "Error".to_string()
                    } else {
                        name
                    },
                    message,
                    stack,
                    value: None,
                });
            }

            // Advance event loop by one tick to process pending timers
            let _ = self.eval(
                "__iv8__.eventLoop.tick()",
                crate::kernel::EvalOpts::default(),
            );
        }

        Err(crate::error::IV8Error::Terminated)
    }

    /// Convert a V8 Global<Value> to RustValue using this kernel's context.
    pub fn global_to_rust_value(
        &mut self,
        global: &v8::Global<v8::Value>,
    ) -> crate::convert::RustValue {
        unsafe {
            self.isolate.enter();
        }
        let result = {
            v8::scope!(handle_scope, &mut self.isolate);
            let context = v8::Local::new(handle_scope, &self.context);
            v8::scope_with_context!(scope, handle_scope, context);
            v8::tc_scope!(tc, scope);
            let local = v8::Local::new(tc, global);
            crate::convert::v8_to_rust_impl(tc, local, 0)
        };
        unsafe {
            self.isolate.exit();
        }
        result
    }
}

impl Drop for EmbeddedV8Kernel {
    fn drop(&mut self) {
        let _lifecycle_guard = KERNEL_LIFECYCLE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Flush localStorage before isolate disposal.
        self.flush_local_storage();
        // Re-enter the isolate before drop — OwnedIsolate expects to be entered
        // SAFETY: we exited after new(), now re-enter for proper cleanup
        unsafe {
            self.isolate.enter();
        }
        // OwnedIsolate::drop will exit and dispose
        live_full_kernels_guard_end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_eval_basic_arithmetic() {
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();
        let result = kernel.eval_to_rust_value("1 + 2");
        assert_eq!(result, crate::convert::RustValue::Int(3));
    }

    #[test]
    fn kernel_eval_string() {
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();
        let result = kernel.eval_to_rust_value("'hello' + ' world'");
        assert_eq!(
            result,
            crate::convert::RustValue::String("hello world".into())
        );
    }

    #[test]
    fn kernel_eval_syntax_error() {
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();
        let err = kernel.eval("function(", EvalOpts::default()).unwrap_err();
        match err {
            IV8Error::Compile { message, line, .. } => {
                // V8 reports various syntax error messages depending on version
                assert!(
                    !message.is_empty(),
                    "compile error message should not be empty"
                );
                assert!(line >= 0, "line should be non-negative");
            }
            other => panic!("expected Compile error, got: {:?}", other),
        }
    }

    #[test]
    fn kernel_eval_runtime_error() {
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();
        let err = kernel
            .eval("throw new TypeError('boom')", EvalOpts::default())
            .unwrap_err();
        match err {
            IV8Error::Js { name, message, .. } => {
                assert_eq!(name, "TypeError");
                assert!(message.contains("boom"), "message: {}", message);
            }
            other => panic!("expected Js error, got: {:?}", other),
        }
    }

    #[test]
    fn kernel_eval_persists_state() {
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();
        kernel.eval("var x = 42", EvalOpts::default()).unwrap();
        let result = kernel.eval_to_rust_value("x + 1");
        assert_eq!(result, crate::convert::RustValue::Int(43));
    }

    #[test]
    fn kernel_eval_increments_count() {
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();
        // Note: kernel creation runs shim evals internally, so count starts > 0
        let baseline = {
            let state = RuntimeState::get(&kernel.isolate);
            *state.eval_count.borrow()
        };

        kernel.eval("1", EvalOpts::default()).unwrap();
        kernel.eval("2", EvalOpts::default()).unwrap();
        kernel.eval("3", EvalOpts::default()).unwrap();

        let state = RuntimeState::get(&kernel.isolate);
        assert_eq!(*state.eval_count.borrow(), baseline + 3);
    }

    #[test]
    fn kernel_microtask_policy_is_explicit() {
        let kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();
        assert_eq!(
            kernel.isolate.get_microtasks_policy(),
            v8::MicrotasksPolicy::Explicit
        );
    }

    #[test]
    fn kernel_environment_accessible() {
        let mut config = KernelConfig::default();
        let mut overrides = std::collections::HashMap::new();
        overrides.insert(
            "navigator.userAgent".to_string(),
            serde_json::Value::String("TestAgent/1.0".to_string()),
        );
        config.environment_overrides = Some(overrides);

        let kernel = EmbeddedV8Kernel::new(config).unwrap();
        assert_eq!(
            kernel.environment().get_str("navigator.userAgent").unwrap(),
            "TestAgent/1.0"
        );
    }

    #[test]
    fn profile_matrix_environment_overrides_are_observable_in_js() {
        use crate::convert::RustValue;

        fn assert_number_eq(actual: RustValue, expected: f64) {
            match actual {
                RustValue::Int(v) => assert_eq!(v as f64, expected),
                RustValue::Float(v) => assert!((v - expected).abs() < f64::EPSILON),
                other => panic!("expected numeric RustValue, got {:?}", other),
            }
        }

        let source = iv8_profile::defaults::default_profile_source();
        let (matrix, validation) = iv8_profile::ProfileMatrix::from_source(&source);
        assert!(
            validation.is_valid(),
            "default profile should validate: {}",
            validation
        );

        let config = KernelConfig::default().with_profile_matrix(&matrix);
        let mut kernel = EmbeddedV8Kernel::new(config).unwrap();

        assert_eq!(
            kernel.eval_to_rust_value("navigator.userAgent"),
            RustValue::String(source.navigator.user_agent)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.platform"),
            RustValue::String(source.navigator.platform)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.vendor"),
            RustValue::String(source.navigator.vendor)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.language"),
            RustValue::String(source.navigator.language)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.languages[0]"),
            RustValue::String(source.navigator.languages[0].clone())
        );
        assert_eq!(
            kernel.eval_to_rust_value("screen.width"),
            RustValue::Int(source.display.screen.width as i64)
        );
        assert_eq!(
            kernel.eval_to_rust_value("screen.availWidth"),
            RustValue::Int(source.display.screen.avail_width as i64)
        );
        assert_eq!(
            kernel.eval_to_rust_value("screen.colorDepth"),
            RustValue::Int(source.display.screen.color_depth as i64)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.webdriver"),
            RustValue::Bool(source.navigator.webdriver)
        );
        assert_number_eq(
            kernel.eval_to_rust_value("window.devicePixelRatio"),
            source.display.window.device_pixel_ratio,
        );
        assert_eq!(
            kernel.eval_to_rust_value("location.href"),
            RustValue::String("about:blank".into())
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.userAgentData.platform"),
            RustValue::String(source.navigator.user_agent_data.platform)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.userAgentData.mobile"),
            RustValue::Bool(source.navigator.user_agent_data.mobile)
        );
        assert!(
            (kernel
                .environment()
                .get_f64("timers.raf_interval_ms")
                .expect("timer projection should be present")
                - (1000.0 / source.timing.fps as f64))
                .abs()
                < f64::EPSILON
        );
        assert_eq!(
            kernel.eval_to_rust_value(
                "document.createElement('canvas').getContext('webgl').getParameter(0x1F00)"
            ),
            RustValue::String(source.identity.gpu.vendor)
        );
        assert_eq!(
            kernel.eval_to_rust_value(
                "document.createElement('canvas').getContext('webgl').getParameter(0x9246)"
            ),
            RustValue::String(source.identity.gpu.webgl_unmasked_renderer)
        );
    }

    #[test]
    fn navigator_profile_runtime_batch_v043() {
        use crate::convert::RustValue;

        let source = iv8_profile::defaults::default_profile_source();
        let (matrix, _) = iv8_profile::ProfileMatrix::from_source(&source);
        let config = KernelConfig::default().with_profile_matrix(&matrix);
        let mut kernel = EmbeddedV8Kernel::new(config).unwrap();

        assert_eq!(
            kernel.eval_to_rust_value("navigator.language"),
            RustValue::String(source.navigator.language)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.languages[0]"),
            RustValue::String(source.navigator.languages[0].clone())
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.platform"),
            RustValue::String(source.navigator.platform)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.webdriver"),
            RustValue::Bool(source.navigator.webdriver)
        );

        let hw = kernel.eval_to_rust_value("navigator.hardwareConcurrency");
        match hw {
            RustValue::Int(v) => assert_eq!(v as f64, source.navigator.hardware_concurrency as f64),
            RustValue::Float(v) => {
                assert!((v - source.navigator.hardware_concurrency as f64).abs() < f64::EPSILON)
            }
            other => panic!("expected numeric hardwareConcurrency, got {:?}", other),
        }

        let dm = kernel.eval_to_rust_value("navigator.deviceMemory");
        match dm {
            RustValue::Int(v) => assert_eq!(v as f64, source.navigator.device_memory as f64),
            RustValue::Float(v) => {
                assert!((v - source.navigator.device_memory as f64).abs() < f64::EPSILON)
            }
            other => panic!("expected numeric deviceMemory, got {:?}", other),
        }
    }

    #[test]
    fn uadata_low_entropy_boundary_v045() {
        use crate::convert::RustValue;

        let source = iv8_profile::defaults::default_profile_source();
        let (matrix, _) = iv8_profile::ProfileMatrix::from_source(&source);
        let config = KernelConfig::default().with_profile_matrix(&matrix);
        let mut kernel = EmbeddedV8Kernel::new(config).unwrap();

        assert_eq!(
            kernel.eval_to_rust_value("navigator.userAgentData.platform"),
            RustValue::String(source.navigator.user_agent_data.platform)
        );
        assert_eq!(
            kernel.eval_to_rust_value("navigator.userAgentData.mobile"),
            RustValue::Bool(source.navigator.user_agent_data.mobile)
        );

        let brands = kernel.eval_to_rust_value("navigator.userAgentData.brands");
        match brands {
            RustValue::Array(ref entries) => {
                assert!(!entries.is_empty(), "brands array should not be empty");
                if let RustValue::Object(ref obj) = entries[0] {
                    assert!(
                        obj.contains_key("brand"),
                        "brands[0] should have 'brand' key"
                    );
                    assert!(
                        obj.contains_key("version"),
                        "brands[0] should have 'version' key"
                    );
                } else {
                    panic!("brands[0] should be an Object");
                }
            }
            other => panic!("expected brands to be an Array, got {:?}", other),
        }
    }

    #[test]
    fn timing_performance_now_boundary_v046() {
        use crate::convert::RustValue;

        let source = iv8_profile::defaults::default_profile_source();
        let (matrix, _) = iv8_profile::ProfileMatrix::from_source(&source);
        let config = KernelConfig::default().with_profile_matrix(&matrix);
        let mut kernel = EmbeddedV8Kernel::new(config).unwrap();

        assert_eq!(
            kernel.eval_to_rust_value("typeof performance.now"),
            RustValue::String("function".into())
        );

        let t0 = kernel.eval_to_rust_value("performance.now()");
        match t0 {
            RustValue::Float(v) => assert!(v >= 0.0, "performance.now() >= 0, got {}", v),
            RustValue::Int(v) => assert!(v >= 0, "performance.now() >= 0, got {}", v),
            other => panic!("expected numeric from performance.now(), got {:?}", other),
        }

        let t1 = kernel.eval_to_rust_value("performance.now()");
        fn as_f64(v: &RustValue) -> f64 {
            match v {
                RustValue::Float(f) => *f,
                RustValue::Int(i) => *i as f64,
                _ => panic!("not numeric"),
            }
        }
        let a = as_f64(&t0);
        let b = as_f64(&t1);
        assert!(b >= a, "performance.now() monotonic: {} then {}", a, b);
    }

    #[test]
    fn performance_memory_quantized_and_stable_v080() {
        use crate::convert::RustValue;

        let source = iv8_profile::defaults::default_profile_source();
        let (matrix, _) = iv8_profile::ProfileMatrix::from_source(&source);
        let config = KernelConfig::default().with_profile_matrix(&matrix);
        let mut kernel = EmbeddedV8Kernel::new(config).unwrap();

        // performance.memory must exist and be an object.
        assert_eq!(
            kernel.eval_to_rust_value("typeof performance.memory"),
            RustValue::String("object".into())
        );

        fn num(kernel: &mut EmbeddedV8Kernel, expr: &str) -> f64 {
            match kernel.eval_to_rust_value(expr) {
                RustValue::Float(f) => f,
                RustValue::Int(i) => i as f64,
                other => panic!("expected number from `{}`, got {:?}", expr, other),
            }
        }

        let limit = num(&mut kernel, "performance.memory.jsHeapSizeLimit");
        let total = num(&mut kernel, "performance.memory.totalJSHeapSize");
        let used = num(&mut kernel, "performance.memory.usedJSHeapSize");

        // All values must be multiples of the 100KB bucket (102400 bytes).
        const BUCKET: f64 = 102_400.0;
        assert!(
            limit > 0.0 && (limit % BUCKET).abs() < f64::EPSILON,
            "jsHeapSizeLimit must be a positive 100KB multiple, got {}",
            limit
        );
        assert!(
            total > 0.0 && (total % BUCKET).abs() < f64::EPSILON,
            "totalJSHeapSize must be a positive 100KB multiple, got {}",
            total
        );
        assert!(
            used > 0.0 && (used % BUCKET).abs() < f64::EPSILON,
            "usedJSHeapSize must be a positive 100KB multiple, got {}",
            used
        );

        // Heap invariant: used <= total <= limit.
        assert!(used <= total, "used ({}) must be <= total ({})", used, total);
        assert!(total <= limit, "total ({}) must be <= limit ({})", total, limit);

        // Per-page stability: repeated reads return identical values.
        let limit2 = num(&mut kernel, "performance.memory.jsHeapSizeLimit");
        let total2 = num(&mut kernel, "performance.memory.totalJSHeapSize");
        let used2 = num(&mut kernel, "performance.memory.usedJSHeapSize");
        assert_eq!(limit, limit2, "jsHeapSizeLimit must be stable across calls");
        assert_eq!(total, total2, "totalJSHeapSize must be stable across calls");
        assert_eq!(used, used2, "usedJSHeapSize must be stable across calls");
    }

    #[test]
    fn performance_now_jitter_breaks_identical_diffs_v080() {
        use crate::convert::RustValue;

        let source = iv8_profile::defaults::default_profile_source();
        let (matrix, _) = iv8_profile::ProfileMatrix::from_source(&source);
        let config = KernelConfig::default().with_profile_matrix(&matrix);
        let mut kernel = EmbeddedV8Kernel::new(config).unwrap();

        fn now(kernel: &mut EmbeddedV8Kernel) -> f64 {
            match kernel.eval_to_rust_value("performance.now()") {
                RustValue::Float(f) => f,
                RustValue::Int(i) => i as f64,
                other => panic!("expected number, got {:?}", other),
            }
        }

        // Sample 10 times in a tight loop with no task advancement.
        let mut samples: Vec<f64> = Vec::with_capacity(10);
        for _ in 0..10 {
            samples.push(now(&mut kernel));
        }

        // Monotonicity: each sample >= previous.
        for w in samples.windows(2) {
            assert!(w[1] >= w[0], "performance.now() not monotonic: {} then {}", w[0], w[1]);
        }

        // Bot-tell guard: not all consecutive diffs are identical. At least
        // one diff must differ from the others (jitter is active).
        let diffs: Vec<f64> = samples.windows(2).map(|w| w[1] - w[0]).collect();
        let first = diffs[0];
        let all_same = diffs.iter().all(|d| (*d - first).abs() < f64::EPSILON);
        // With the monotonic jitter, consecutive calls strictly increase, so
        // at least the first diff (0 if base didn't move) differs from later
        // diffs (0.0011). Assert not-all-identical.
        assert!(!all_same, "performance.now() diffs all identical ({}) — jitter not active", first);
    }

    #[test]
    fn native_code_tostring_boundary_v047() {
        use crate::convert::RustValue;

        let source = iv8_profile::defaults::default_profile_source();
        let (matrix, _) = iv8_profile::ProfileMatrix::from_source(&source);
        let config = KernelConfig::default().with_profile_matrix(&matrix);
        let mut kernel = EmbeddedV8Kernel::new(config).unwrap();

        assert_eq!(
            kernel.eval_to_rust_value("typeof eval.toString"),
            RustValue::String("function".into())
        );

        let ts = kernel.eval_to_rust_value("eval.toString()");
        match ts {
            RustValue::String(s) => {
                assert!(
                    s.contains("function"),
                    "eval.toString() must contain 'function', got '{}'",
                    s
                );
                assert!(
                    s.contains("[native code]"),
                    "eval.toString() must contain '[native code]', got '{}'",
                    s
                );
            }
            other => panic!("expected string from eval.toString(), got {:?}", other),
        }
    }

    #[test]
    fn event_loop_microtask_drain_alignment_v080() {
        // B4: Verify microtask drain happens after eval (HTML spec alignment).
        // Promise.then callbacks are microtasks that should drain before
        // the next eval call.
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();

        // Set up a microtask via Promise.resolve().then()
        kernel
            .eval(
                "globalThis.__mt_result = 'before'; Promise.resolve().then(function() { globalThis.__mt_result = 'after'; })",
                EvalOpts::default(),
            )
            .ok();

        // After eval returns, microtasks should have drained
        let result = kernel.eval_to_rust_value("globalThis.__mt_result");
        assert_eq!(
            result,
            crate::convert::RustValue::String("after".into()),
            "microtask should drain after eval (HTML spec microtask checkpoint)"
        );
    }

    #[test]
    fn event_loop_settimeout_order_alignment_v080() {
        // B4: Verify setTimeout callbacks execute in registration order.
        // Note: setTimeout timers require event loop time advancement to fire.
        // page_load does not auto-advance time, so we verify the timer queue
        // accepts registrations and IDs are sequential.
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();

        // setTimeout returns timer IDs that should be sequential
        let id1 = kernel.eval_to_rust_value("setTimeout(function(){}, 0)");
        let id2 = kernel.eval_to_rust_value("setTimeout(function(){}, 0)");
        let id3 = kernel.eval_to_rust_value("setTimeout(function(){}, 0)");

        // Timer IDs should be sequential positive integers
        let id_vals: Vec<i64> = [id1, id2, id3]
            .iter()
            .map(|v| match v {
                crate::convert::RustValue::Int(i) => *i,
                _ => -1,
            })
            .collect();
        assert!(id_vals[0] >= 1, "first timer ID should be >= 1, got {}", id_vals[0]);
        assert_eq!(
            id_vals[1],
            id_vals[0] + 1,
            "second timer ID should be sequential"
        );
        assert_eq!(
            id_vals[2],
            id_vals[0] + 2,
            "third timer ID should be sequential"
        );
    }

    #[test]
    fn event_loop_microtask_before_macrotask_v080() {
        // B4: Verify microtasks drain after eval (HTML spec microtask checkpoint).
        // Promise.then is a microtask that drains before the next eval.
        // setTimeout is a macrotask that requires event loop time advancement.
        let mut kernel = EmbeddedV8Kernel::new(KernelConfig::default()).unwrap();

        // Register a microtask and a macrotask
        kernel
            .eval(
                r#"
                globalThis.__seq = [];
                setTimeout(function() { globalThis.__seq.push('timeout'); }, 0);
                Promise.resolve().then(function() { globalThis.__seq.push('microtask'); });
                "#,
                EvalOpts::default(),
            )
            .ok();

        // After eval, microtask should have drained but macrotask should not
        let result = kernel.eval_to_rust_value("globalThis.__seq.join(',')");
        assert_eq!(
            result,
            crate::convert::RustValue::String("microtask".into()),
            "microtask must drain after eval; setTimeout macrotask should NOT fire yet"
        );
    }
}


// ─── Native Function.prototype.toString (anti-detection) ────────────────────
//
// Installs Function.prototype.toString as a genuine native, NON-constructable
// function. A JS-function override is detectable: `class X extends
// Function.prototype.toString {}` does not throw (JS functions are
// constructors), and V8 renders the resulting TypeError message via its C++
// ToString (bypassing any JS shim), leaking the shim's source. A native fn
// (no JS source + ConstructorBehavior::Throw) renders as `[native code]`
// everywhere and throws correctly on `extends`, matching Chrome.
//
// The real V8 toString is passed as the callback `data`: it renders real source
// for user functions and `[native code]` for genuine natives; shim wrappers
// tagged __iv8_native (by FUNCTION_TO_STRING_FIX_JS) get a synthesized
// `function NAME() { [native code] }`.
fn install_native_fn_tostring(
    scope: &v8::PinScope<'_, '_>,
    global: v8::Local<v8::Object>,
) -> bool {
    let func_key = crate::v8_utils::v8_string(scope, "Function");
    let func_ctor = match global.get(scope, func_key.into()) {
        Some(v) if v.is_object() => v,
        _ => return false,
    };
    let func_ctor_obj: v8::Local<v8::Object> = unsafe { v8::Local::cast_unchecked(func_ctor) };
    let proto_key = crate::v8_utils::v8_string(scope, "prototype");
    let proto = match func_ctor_obj.get(scope, proto_key.into()) {
        Some(v) if v.is_object() => v,
        _ => return false,
    };
    let proto_obj: v8::Local<v8::Object> = unsafe { v8::Local::cast_unchecked(proto) };
    let ts_key = crate::v8_utils::v8_string(scope, "toString");
    let orig_ts = match proto_obj.get(scope, ts_key.into()) {
        Some(v) if v.is_function() => v,
        _ => return false,
    };
    let native = match v8::Function::builder_raw(native_fn_tostring_trampoline)
        .data(orig_ts)
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .length(0)
        .build(scope)
    {
        Some(f) => f,
        None => return false,
    };
    let name_str = crate::v8_utils::v8_string(scope, "toString");
    native.set_name(name_str);
    proto_obj.set(scope, ts_key.into(), native.into());
    true
}

unsafe extern "C" fn native_fn_tostring_trampoline(info: *const v8::FunctionCallbackInfo) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info_ref = unsafe { &*info };
        v8::callback_scope!(unsafe scope, info_ref);
        let args = v8::FunctionCallbackArguments::from_function_callback_info(info_ref);
        let mut rv = v8::ReturnValue::from_function_callback_info(info_ref);
        let this = args.this();
        let data = args.data();
        if !data.is_function() {
            let out = crate::v8_utils::v8_string(scope, "function toString() { [native code] }");
            rv.set(out.into());
            return;
        }
        let orig_fn: v8::Local<v8::Function> = unsafe { v8::Local::cast_unchecked(data) };
        let no_args: [v8::Local<v8::Value>; 0] = [];
        let src = orig_fn.call(scope, this.into(), &no_args);
        let src_str = match src {
            Some(v) => v.to_rust_string_lossy(scope),
            None => {
                let out = crate::v8_utils::v8_string(scope, "function () { [native code] }");
                rv.set(out.into());
                return;
            }
        };
        // Genuine native (or our own native toString): V8 already says [native code].
        if src_str.contains("[native code]") {
            let out = crate::v8_utils::v8_string(scope, &src_str);
            rv.set(out.into());
            return;
        }
        // Shim wrapper tagged __iv8_native -> synthesize native form.
        let marker_key = crate::v8_utils::v8_string(scope, "__iv8_native");
        let is_native = this
            .get(scope, marker_key.into())
            .map(|v| v.is_true())
            .unwrap_or(false);
        if is_native {
            let name_key = crate::v8_utils::v8_string(scope, "name");
            let name = this
                .get(scope, name_key.into())
                .map(|v| v.to_rust_string_lossy(scope))
                .unwrap_or_default();
            let out_s = if name.is_empty() {
                "function () { [native code] }".to_string()
            } else {
                format!("function {}() {{ [native code] }}", name)
            };
            let out = crate::v8_utils::v8_string(scope, &out_s);
            rv.set(out.into());
            return;
        }
        // User JS function: real source.
        let out = crate::v8_utils::v8_string(scope, &src_str);
        rv.set(out.into());
    }));
}
