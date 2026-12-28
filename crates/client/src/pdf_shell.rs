//! Persistent offline PDF.js sandbox shell served at `_pdf-shell/viewer.html`.
//!
//! Security model:
//! - Served under `sandbox allow-scripts` (opaque `null` origin, NEVER `allow-same-origin` and NEVER `'self'`).
//! - Zero external network access (`default-src 'none'`, no `https:` / `http:`).
//! - Parent window fetches offline `./pdfjs-assets/{pdf.mjs,pdf.worker.mjs,cmaps/*,standard_fonts/*}` from
//!   its own origin and transfers scripts, CMaps, standard fonts, and HTTP 206 byte ranges over verified
//!   `postMessage` (`ev.source === window.parent` + `channelId` + `docSeq`).
//! - PDF.js runs with `isEvalSupported: false`, `useWorkerFetch: false`, `disableAutoFetch: true`,
//!   and a direct `blob:` ES module `Worker` wrapped in `PDFWorker({ port })` (`script-src 'unsafe-inline' blob:; worker-src blob:`).

/// Meta-safe CSP for `_pdf-shell/viewer.html` (no `sandbox` directive inside `<meta>`, zero `'self'`/`https:`).
pub fn pdf_shell_meta_csp() -> &'static str {
    "default-src 'none'; script-src 'unsafe-inline' blob:; worker-src blob:; style-src 'unsafe-inline' blob:; img-src blob: data:; font-src data: blob:; connect-src blob: data:; object-src 'none'; base-uri 'none'; form-action 'none'"
}

/// HTTP response header CSP for `_pdf-shell/viewer.html` (strict opaque `null` origin sandbox).
pub fn pdf_shell_header_csp() -> &'static str {
    "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' blob:; worker-src blob:; style-src 'unsafe-inline' blob:; img-src blob: data:; font-src data: blob:; connect-src blob: data:; object-src 'none'; base-uri 'none'; form-action 'none'"
}

const PDF_SHELL_TEMPLATE: &str = r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="__META_CSP__">
<style>
  * { box-sizing: border-box; }
  html, body {
    margin: 0;
    padding: 0;
    width: 100%;
    height: 100%;
    background: #eef0f4;
    color: #1f2328;
    font-family: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    overflow: hidden;
  }
  body.dark {
    background: #181a1f;
    color: #e6edf3;
  }
  body.mode-embed {
    background: transparent;
    overflow: hidden;
  }
  #scroller {
    width: 100%;
    height: 100%;
    overflow: auto;
    padding: 14px 12px 28px;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 14px;
  }
  body.mode-embed #scroller {
    padding: 0;
    gap: 0;
    overflow: auto;
    height: 100%;
  }
  #status {
    font-size: 12px;
    opacity: 0.72;
    padding: 20px 12px;
    text-align: center;
  }
  .page-slot {
    position: relative;
    background: #ffffff;
    box-shadow: 0 2px 10px rgba(0, 0, 0, 0.12);
    border-radius: 3px;
    overflow: hidden;
    flex-shrink: 0;
    user-select: text;
  }
  body.dark .page-slot {
    box-shadow: 0 2px 14px rgba(0, 0, 0, 0.48);
  }
  body.mode-embed .page-slot {
    box-shadow: none;
    border-radius: 0;
  }
  body.tool-rect .page-slot {
    cursor: crosshair;
    user-select: none;
  }
  .page-canvas {
    display: block;
    width: 100%;
    height: 100%;
  }
  .page-num-pill {
    position: absolute;
    right: 8px;
    bottom: 6px;
    font-size: 10px;
    line-height: 1;
    padding: 3px 6px;
    border-radius: 4px;
    background: rgba(15, 23, 42, 0.62);
    color: #f8fafc;
    pointer-events: none;
    opacity: 0.75;
    z-index: 4;
  }
  body.mode-embed .page-num-pill {
    display: none;
  }
  .text-layer {
    position: absolute;
    inset: 0;
    overflow: hidden;
    z-index: 2;
    line-height: 1;
    -webkit-text-size-adjust: none;
    text-size-adjust: none;
  }
  body.tool-rect .text-layer {
    pointer-events: none;
  }
  .tl-span {
    position: absolute;
    white-space: pre;
    color: transparent;
    transform-origin: 0 0;
    cursor: text;
  }
  .tl-span::selection,
  .tl-span *::selection {
    background: rgba(59, 130, 246, 0.32);
    color: transparent;
  }
  .tl-sel {
    background: rgba(250, 204, 21, 0.44);
    color: transparent;
    border-radius: 2px;
  }
  .tl-hit {
    background: rgba(251, 146, 60, 0.36);
    color: transparent;
    border-radius: 2px;
  }
  .tl-hit.active {
    background: rgba(234, 88, 12, 0.56);
    outline: 1px solid rgba(234, 88, 12, 0.9);
  }
  .rect-focus {
    position: absolute;
    border: 2px solid #2563eb;
    background: rgba(59, 130, 246, 0.14);
    border-radius: 2px;
    pointer-events: none;
    z-index: 5;
  }
  .rect-draft {
    position: absolute;
    border: 1.5px dashed #2563eb;
    background: rgba(59, 130, 246, 0.16);
    pointer-events: none;
    z-index: 6;
  }
</style>
</head>
<body>
<div id="scroller"><div id="status">Loading PDF…</div></div>
<script>
(function() {
  var MAX_RENDERED_PAGES = 14;
  var MAX_OUTLINE_DEPTH = 12;
  var MAX_OUTLINE_NODES = 500;

  var scroller = document.getElementById("scroller");
  var channelId = "";
  var docSeq = 0;
  var initSeq = 0;
  var findSeq = 0;
  var pdfjsLib = null;
  var pdfDoc = null;
  var activeLoadingTask = null;
  var activeWorker = null;
  var activeRawWorker = null;
  var cancelWorkerStartup = null;
  var libBlobUrl = null;
  var workerBlobUrl = null;
  var mode = "full";
  var currentScaleMode = "fit";
  var currentScale = 1.0;
  var currentTool = "select";
  var activePage = 1;
  var targetSelection = null;
  var targetSelectionPage = 0;
  var targetRect = null;
  var targetRectPage = 0;
  var findQuery = "";
  var findHits = [];
  var findCursor = -1;
  var pageSlots = [];
  var embedSlot = null;
  var embedRenderTask = null;
  var pageStates = new Map();
  var pageTextCache = new Map();
  var renderedPageOrder = [];
  var observer = null;
  var pendingReqs = new Map();
  var reqSeq = 0;
  var extractTimer = null;
  var renderTimer = null;
  var lastObservedWidth = 0;
  var measureCanvas = document.createElement("canvas");
  var measureCtx = measureCanvas.getContext("2d");

  function post(msg) {
    try { window.parent.postMessage(msg, "*"); } catch (e) {}
  }

  function postDoc(msg) {
    post(Object.assign({ channelId: channelId, docSeq: docSeq }, msg));
  }

  function clearStatus(msg) {
    scroller.textContent = "";
    if (msg) {
      var div = document.createElement("div");
      div.id = "status";
      div.textContent = msg;
      scroller.appendChild(div);
    }
  }

  function getSlotForPage(pageNum) {
    return mode === "embed" ? embedSlot : (pageSlots[pageNum - 1] || null);
  }

  function reportHeight() {
    if (mode !== "embed" || !channelId) return;
    var slot = embedSlot;
    var rawH = slot ? slot.offsetHeight : (scroller.scrollHeight || 240);
    var h = Math.max(80, Math.min(1600, Math.ceil(rawH)));
    postDoc({ type: "yi-pdf-height", height: h });
  }

  var ro = typeof ResizeObserver !== "undefined" ? new ResizeObserver(function() {
    var curW = Math.round(document.body.clientWidth || window.innerWidth || 0);
    if (Math.abs(curW - lastObservedWidth) < 2) return;
    lastObservedWidth = curW;
    if (currentScaleMode === "fit" && pdfDoc) {
      if (renderTimer) clearTimeout(renderTimer);
      renderTimer = setTimeout(function() {
        renderTimer = null;
        if (pdfDoc) void rerenderAll();
      }, 120);
    }
  }) : null;
  if (ro) {
    lastObservedWidth = Math.round(document.body.clientWidth || window.innerWidth || 0);
    ro.observe(document.body);
  }

  function requestParentAsset(type, payload) {
    return new Promise(function(resolve, reject) {
      var id = ++reqSeq;
      var timer = setTimeout(function() {
        pendingReqs.delete(id);
        reject(new Error("Parent asset timeout: " + type));
      }, 30000);
      pendingReqs.set(id, {
        resolve: function(val) { clearTimeout(timer); resolve(val); },
        reject: function(err) { clearTimeout(timer); reject(err); }
      });
      postDoc(Object.assign({ type: type, reqId: id }, payload));
    });
  }

  function failAllPending(reason) {
    pendingReqs.forEach(function(p) { p.reject(new Error(reason)); });
    pendingReqs.clear();
  }

  function evictPageCanvas(pageNum) {
    var slot = pageSlots[pageNum - 1];
    var st = pageStates.get(pageNum);
    if (st) {
      if (st.renderTask && typeof st.renderTask.cancel === "function") {
        try { st.renderTask.cancel(); } catch (e) {}
        st.renderTask = null;
      }
      st.rendering = false;
      st.renderedScale = 0;
    }
    if (slot) {
      var canvas = slot.querySelector(".page-canvas");
      if (canvas) {
        canvas.width = 0;
        canvas.height = 0;
        canvas.remove();
      }
      var tl = slot.querySelector(".text-layer");
      if (tl) tl.textContent = "";
    }
  }

  function touchRenderedPage(pageNum) {
    if (mode !== "full") return;
    var idx = renderedPageOrder.indexOf(pageNum);
    if (idx >= 0) renderedPageOrder.splice(idx, 1);
    renderedPageOrder.push(pageNum);
    while (renderedPageOrder.length > MAX_RENDERED_PAGES) {
      var evictIdx = -1;
      for (var i = 0; i < renderedPageOrder.length; i++) {
        if (Math.abs(renderedPageOrder[i] - activePage) > 4) {
          evictIdx = i;
          break;
        }
      }
      if (evictIdx < 0) break;
      var evictPage = renderedPageOrder.splice(evictIdx, 1)[0];
      evictPageCanvas(evictPage);
    }
  }

  function destroyLoadingAndWorker() {
    if (cancelWorkerStartup) {
      var cancelFn = cancelWorkerStartup;
      cancelWorkerStartup = null;
      try { cancelFn(); } catch (e) {}
    }
    if (activeLoadingTask) {
      try { void activeLoadingTask.destroy(); } catch (e) {}
      activeLoadingTask = null;
    }
    if (activeWorker) {
      try { activeWorker.destroy(); } catch (e) {}
      activeWorker = null;
    }
    if (activeRawWorker) {
      try { activeRawWorker.terminate(); } catch (e) {}
      activeRawWorker = null;
    }
  }

  function cleanupDoc() {
    findSeq++;
    if (extractTimer) { clearTimeout(extractTimer); extractTimer = null; }
    if (renderTimer) { clearTimeout(renderTimer); renderTimer = null; }
    if (observer) { observer.disconnect(); observer = null; }
    if (embedRenderTask && typeof embedRenderTask.cancel === "function") {
      try { embedRenderTask.cancel(); } catch (e) {}
      embedRenderTask = null;
    }
    pageStates.forEach(function(st) {
      if (st.renderTask && typeof st.renderTask.cancel === "function") {
        try { st.renderTask.cancel(); } catch (e) {}
      }
    });
    pageStates.clear();
    pageTextCache.clear();
    renderedPageOrder = [];
    pageSlots = [];
    embedSlot = null;
    findHits = [];
    findCursor = -1;
    if (pdfDoc) {
      try { void pdfDoc.destroy(); } catch (e) {}
      pdfDoc = null;
    }
    destroyLoadingAndWorker();
    failAllPending("PDF session reset");
  }

  window.addEventListener("beforeunload", function() {
    cleanupDoc();
    if (libBlobUrl) { URL.revokeObjectURL(libBlobUrl); libBlobUrl = null; }
    if (workerBlobUrl) { URL.revokeObjectURL(workerBlobUrl); workerBlobUrl = null; }
  });

  function computeScaleForPage(baseWidth) {
    if (currentScaleMode !== "fit") {
      return Math.max(0.4, Math.min(3.0, Number(currentScale) || 1.0));
    }
    var pad = mode === "embed" ? 4 : 36;
    var avail = Math.max(220, (scroller.clientWidth || window.innerWidth || 640) - pad);
    return Math.max(0.4, Math.min(2.4, avail / Math.max(1, baseWidth)));
  }

  function buildSpanWithMarks(span, str, idx, pageNum) {
    span.textContent = "";
    if (!str) return;
    var marks = [];
    if (targetSelection && targetSelectionPage === pageNum) {
      var a = targetSelection[0], b = targetSelection[1], c = targetSelection[2], d = targetSelection[3];
      if (idx >= a && idx <= c) {
        var s0 = idx === a ? Math.max(0, Math.min(str.length, b)) : 0;
        var s1 = idx === c ? Math.max(s0, Math.min(str.length, d)) : str.length;
        if (s1 > s0) marks.push({ start: s0, end: s1, cls: "tl-sel" });
      }
    }
    if (findQuery) {
      var needle = findQuery.toLowerCase();
      var lower = str.toLowerCase();
      var from = 0;
      var activeHit = findCursor >= 0 ? findHits[findCursor] : null;
      while (from <= lower.length - needle.length && needle.length > 0) {
        var pos = lower.indexOf(needle, from);
        if (pos < 0) break;
        var isAct = activeHit && activeHit.page === pageNum && activeHit.itemIdx === idx && activeHit.offset === pos;
        marks.push({ start: pos, end: pos + needle.length, cls: isAct ? "tl-hit active" : "tl-hit" });
        from = pos + needle.length;
      }
    }
    if (marks.length === 0) {
      span.appendChild(document.createTextNode(str));
      return;
    }
    marks.sort(function(x, y) { return x.start - y.start || x.end - y.end; });
    var cursor = 0;
    for (var i = 0; i < marks.length; i++) {
      var mk = marks[i];
      if (mk.start > cursor) {
        span.appendChild(document.createTextNode(str.slice(cursor, mk.start)));
      }
      var segStart = Math.max(cursor, mk.start);
      if (mk.end > segStart) {
        var el = document.createElement("mark");
        el.className = mk.cls;
        el.textContent = str.slice(segStart, mk.end);
        span.appendChild(el);
        cursor = mk.end;
      }
    }
    if (cursor < str.length) {
      span.appendChild(document.createTextNode(str.slice(cursor)));
    }
  }

  function renderTextLayer(layerEl, textContent, viewport, pageNum, offsetX, offsetY) {
    layerEl.textContent = "";
    var frag = document.createDocumentFragment();
    var items = (textContent && textContent.items) || [];
    for (var i = 0; i < items.length; i++) {
      var item = items[i];
      if (!item || typeof item.str !== "string" || item.str.length === 0) continue;
      var tx = pdfjsLib.Util.transform(viewport.transform, item.transform);
      var fontHeight = Math.hypot(tx[2], tx[3]) || Math.hypot(tx[0], tx[1]) || 10;
      var angle = Math.atan2(tx[1], tx[0]);
      var span = document.createElement("span");
      span.className = "tl-span";
      span.setAttribute("data-idx", String(i));
      span.setAttribute("data-page", String(pageNum));
      var left = tx[4] - offsetX;
      var top = tx[5] - fontHeight * 0.85 - offsetY;
      span.style.left = left.toFixed(2) + "px";
      span.style.top = top.toFixed(2) + "px";
      span.style.fontSize = fontHeight.toFixed(2) + "px";
      span.style.fontFamily = "sans-serif";
      buildSpanWithMarks(span, item.str, i, pageNum);
      if (measureCtx && item.width > 0) {
        measureCtx.font = fontHeight.toFixed(2) + "px sans-serif";
        var measured = measureCtx.measureText(item.str).width;
        var targetW = item.width * viewport.scale;
        if (measured > 0 && targetW > 0) {
          var sx = Math.max(0.25, Math.min(4.0, targetW / measured));
          span.style.transform = (Math.abs(angle) > 0.001 ? "rotate(" + angle.toFixed(4) + "rad) " : "") + "scaleX(" + sx.toFixed(4) + ")";
        } else if (Math.abs(angle) > 0.001) {
          span.style.transform = "rotate(" + angle.toFixed(4) + "rad)";
        }
      } else if (Math.abs(angle) > 0.001) {
        span.style.transform = "rotate(" + angle.toFixed(4) + "rad)";
      }
      frag.appendChild(span);
    }
    layerEl.appendChild(frag);
  }

  function updateRectFocusOverlay(slot, viewport, pageNum) {
    var old = slot.querySelector(".rect-focus");
    if (old) old.remove();
    if (mode !== "full" || !targetRect || targetRectPage !== pageNum) return;
    var vr = viewport.convertToViewportRectangle(targetRect);
    var x1 = Math.min(vr[0], vr[2]);
    var y1 = Math.min(vr[1], vr[3]);
    var w = Math.max(4, Math.abs(vr[2] - vr[0]));
    var h = Math.max(4, Math.abs(vr[3] - vr[1]));
    var box = document.createElement("div");
    box.className = "rect-focus";
    box.style.left = x1.toFixed(1) + "px";
    box.style.top = y1.toFixed(1) + "px";
    box.style.width = w.toFixed(1) + "px";
    box.style.height = h.toFixed(1) + "px";
    slot.appendChild(box);
  }

  function scrollActiveHighlightIntoView(slot, pageNum) {
    if (!slot) return;
    var activeHit = findCursor >= 0 ? findHits[findCursor] : null;
    if (activeHit && activeHit.page === pageNum) {
      var hitEl = slot.querySelector(".tl-hit.active");
      if (hitEl && typeof hitEl.scrollIntoView === "function") {
        hitEl.scrollIntoView({ block: "center", behavior: "auto" });
        return;
      }
    }
    if (targetSelection && targetSelectionPage === pageNum) {
      var selMark = slot.querySelector(".tl-sel");
      if (selMark && typeof selMark.scrollIntoView === "function") {
        selMark.scrollIntoView({ block: "center", behavior: "auto" });
        return;
      }
    }
    if (mode === "full" && targetRect && targetRectPage === pageNum) {
      var rectBox = slot.querySelector(".rect-focus");
      if (rectBox && typeof rectBox.scrollIntoView === "function") {
        rectBox.scrollIntoView({ block: "center", behavior: "auto" });
      }
    }
  }

  async function renderPageSlot(pageNum, token) {
    if (!pdfDoc || token !== initSeq) return;
    var slot = getSlotForPage(pageNum);
    if (!slot) return;
    if (mode === "embed") {
      slot.setAttribute("data-page", String(pageNum));
      if (embedRenderTask && typeof embedRenderTask.cancel === "function") {
        try { embedRenderTask.cancel(); } catch (e) {}
        embedRenderTask = null;
      }
    }
    var st = pageStates.get(pageNum);
    if (!st) {
      st = { rendering: false, renderedScale: 0, renderTask: null, viewport: null, cropOffsetX: 0, cropOffsetY: 0 };
      pageStates.set(pageNum, st);
    }
    if (st.renderTask && typeof st.renderTask.cancel === "function") {
      try { st.renderTask.cancel(); } catch (e) {}
      st.renderTask = null;
    }
    st.rendering = true;
    try {
      var page = await pdfDoc.getPage(pageNum);
      if (token !== initSeq || !pdfDoc) return;
      if (mode === "embed" && pageNum !== activePage) {
        st.rendering = false;
        return;
      }
      var baseVp = page.getViewport({ scale: 1 });
      var dpr = Math.min(window.devicePixelRatio || 1, 2);

      // Cropped region embed mode (`![[doc.pdf#page=N&rect=x1,y1,x2,y2]]`)
      if (mode === "embed" && targetRect && targetRectPage === pageNum) {
        var vr = baseVp.convertToViewportRectangle(targetRect);
        var rx1 = Math.max(0, Math.min(vr[0], vr[2]));
        var ry1 = Math.max(0, Math.min(vr[1], vr[3]));
        var rx2 = Math.min(baseVp.width, Math.max(vr[0], vr[2]));
        var ry2 = Math.min(baseVp.height, Math.max(vr[1], vr[3]));
        var cropW = Math.max(16, rx2 - rx1);
        var cropH = Math.max(16, ry2 - ry1);
        var availW = Math.max(220, (scroller.clientWidth || window.innerWidth || 640) - 4);
        var scale = Math.max(0.6, Math.min(2.4, availW / cropW));
        var cssW = Math.ceil(cropW * scale);
        var cssH = Math.ceil(cropH * scale);
        var vp = page.getViewport({ scale: scale });
        st.viewport = vp;
        st.cropOffsetX = rx1 * scale;
        st.cropOffsetY = ry1 * scale;
        slot.style.width = cssW + "px";
        slot.style.height = cssH + "px";
        var canvas = slot.querySelector(".page-canvas");
        if (!canvas) {
          canvas = document.createElement("canvas");
          canvas.className = "page-canvas";
          slot.insertBefore(canvas, slot.firstChild);
        }
        canvas.width = Math.max(1, Math.ceil(cssW * dpr));
        canvas.height = Math.max(1, Math.ceil(cssH * dpr));
        var ctx = canvas.getContext("2d");
        if (ctx) {
          ctx.setTransform(1, 0, 0, 1, 0, 0);
          ctx.fillStyle = "#ffffff";
          ctx.fillRect(0, 0, canvas.width, canvas.height);
          var task = page.render({
            canvasContext: ctx,
            viewport: vp,
            transform: [dpr, 0, 0, dpr, -st.cropOffsetX * dpr, -st.cropOffsetY * dpr]
          });
          st.renderTask = task;
          embedRenderTask = task;
          await task.promise;
          if (token !== initSeq) return;
          st.renderTask = null;
          if (embedRenderTask === task) embedRenderTask = null;
        }
        var tc = pageTextCache.get(pageNum);
        if (!tc) {
          tc = await page.getTextContent();
          if (token !== initSeq) return;
          pageTextCache.set(pageNum, tc);
        }
        var tl = slot.querySelector(".text-layer");
        if (tl) renderTextLayer(tl, tc, vp, pageNum, st.cropOffsetX, st.cropOffsetY);
        st.renderedScale = scale;
        st.rendering = false;
        reportHeight();
        return;
      }

      var scale = computeScaleForPage(baseVp.width);
      var vp = page.getViewport({ scale: scale });
      st.viewport = vp;
      st.cropOffsetX = 0;
      st.cropOffsetY = 0;
      var cssW = Math.ceil(vp.width);
      var cssH = Math.ceil(vp.height);
      slot.style.width = cssW + "px";
      slot.style.height = cssH + "px";
      var canvas = slot.querySelector(".page-canvas");
      if (!canvas) {
        canvas = document.createElement("canvas");
        canvas.className = "page-canvas";
        slot.insertBefore(canvas, slot.firstChild);
      }
      canvas.width = Math.max(1, Math.ceil(cssW * dpr));
      canvas.height = Math.max(1, Math.ceil(cssH * dpr));
      var ctx = canvas.getContext("2d");
      if (ctx) {
        ctx.setTransform(1, 0, 0, 1, 0, 0);
        ctx.fillStyle = "#ffffff";
        ctx.fillRect(0, 0, canvas.width, canvas.height);
        var task = page.render({
          canvasContext: ctx,
          viewport: vp,
          transform: dpr !== 1 ? [dpr, 0, 0, dpr, 0, 0] : undefined
        });
        st.renderTask = task;
        if (mode === "embed") embedRenderTask = task;
        await task.promise;
        if (token !== initSeq) return;
        st.renderTask = null;
        if (embedRenderTask === task) embedRenderTask = null;
      }
      var tc = pageTextCache.get(pageNum);
      if (!tc) {
        tc = await page.getTextContent();
        if (token !== initSeq) return;
        pageTextCache.set(pageNum, tc);
      }
      var tl = slot.querySelector(".text-layer");
      if (tl) renderTextLayer(tl, tc, vp, pageNum, 0, 0);
      updateRectFocusOverlay(slot, vp, pageNum);
      scrollActiveHighlightIntoView(slot, pageNum);
      st.renderedScale = scale;
      st.rendering = false;
      touchRenderedPage(pageNum);
      reportHeight();
    } catch (err) {
      st.rendering = false;
      if (err && err.name === "RenderingCancelledException") return;
      if (token === initSeq) {
        postDoc({ type: "yi-pdf-error", message: String(err && err.message ? err.message : err) });
      }
    }
  }

  async function rerenderAll() {
    var token = initSeq;
    if (!pdfDoc) return;
    if (mode === "embed") {
      await renderPageSlot(activePage, token);
      return;
    }
    var firstPage = await pdfDoc.getPage(1);
    if (token !== initSeq) return;
    var baseVp = firstPage.getViewport({ scale: 1 });
    var estScale = computeScaleForPage(baseVp.width);
    var estW = Math.ceil(baseVp.width * estScale);
    var estH = Math.ceil(baseVp.height * estScale);
    for (var i = 0; i < pageSlots.length; i++) {
      var p = i + 1;
      var slot = pageSlots[i];
      var st = pageStates.get(p);
      if (st && st.renderedScale > 0) {
        st.renderedScale = 0;
        var rect = slot.getBoundingClientRect();
        if (rect.bottom >= -400 && rect.top <= (window.innerHeight || 900) + 400) {
          void renderPageSlot(p, token);
        } else {
          evictPageCanvas(p);
          slot.style.width = estW + "px";
          slot.style.height = estH + "px";
        }
      } else {
        slot.style.width = estW + "px";
        slot.style.height = estH + "px";
      }
    }
  }

  function refreshTextHighlights(pageNum, shouldScrollHit) {
    var slot = getSlotForPage(pageNum);
    var st = pageStates.get(pageNum);
    var tc = pageTextCache.get(pageNum);
    if (!slot || !st || !st.viewport || !tc) return;
    if (mode === "embed" && pageNum !== activePage) return;
    var tl = slot.querySelector(".text-layer");
    if (tl) renderTextLayer(tl, tc, st.viewport, pageNum, st.cropOffsetX || 0, st.cropOffsetY || 0);
    updateRectFocusOverlay(slot, st.viewport, pageNum);
    if (shouldScrollHit) scrollActiveHighlightIntoView(slot, pageNum);
  }

  function scrollToPage(pageNum, opts) {
    if (!pdfDoc) return;
    var clamped = Math.max(1, Math.min(pdfDoc.numPages, Math.floor(pageNum) || 1));
    activePage = clamped;
    postDoc({ type: "yi-pdf-page-change", page: clamped });
    if (mode === "embed") {
      void renderPageSlot(clamped, initSeq);
      return;
    }
    var slot = pageSlots[clamped - 1];
    if (!slot) return;
    slot.scrollIntoView({ behavior: opts && opts.smooth ? "smooth" : "auto", block: "start" });
    var st = pageStates.get(clamped);
    if (!st || !st.renderedScale) {
      void renderPageSlot(clamped, initSeq);
    } else {
      refreshTextHighlights(clamped, true);
    }
  }

  async function resolveOutlineItems(items, depth, budget) {
    if (!Array.isArray(items) || !pdfDoc || depth >= MAX_OUTLINE_DEPTH || budget.remaining <= 0) return [];
    var out = [];
    for (var i = 0; i < Math.min(items.length, 200); i++) {
      if (budget.remaining <= 0) break;
      budget.remaining--;
      var it = items[i];
      var pageNum = 1;
      try {
        var dest = typeof it.dest === "string" ? await pdfDoc.getDestination(it.dest) : it.dest;
        if (Array.isArray(dest) && dest[0]) {
          var refIdx = await pdfDoc.getPageIndex(dest[0]);
          if (Number.isInteger(refIdx) && refIdx >= 0) pageNum = refIdx + 1;
        }
      } catch (e) {}
      var sub = it.items && it.items.length ? await resolveOutlineItems(it.items, depth + 1, budget) : [];
      out.push({ title: String(it.title || "").trim() || ("Page " + pageNum), page: pageNum, items: sub });
    }
    return out;
  }

  function scheduleTextExtraction(token) {
    if (!pdfDoc) return;
    var maxPages = Math.min(pdfDoc.numPages, 400);
    var cur = 1;
    var pages = [];
    function step() {
      if (token !== initSeq || !pdfDoc) return;
      if (cur > maxPages) {
        if (pages.length > 0) {
          postDoc({ type: "yi-pdf-extracted", pages: pages });
        }
        return;
      }
      var p = cur++;
      var cached = pageTextCache.get(p);
      // Do NOT populate pageTextCache here so extracted TextContent objects are GC'd immediately
      var prom = cached
        ? Promise.resolve(cached)
        : pdfDoc.getPage(p).then(function(pg) { return pg.getTextContent(); });
      prom.then(function(tc) {
        if (token !== initSeq) return;
        var text = (tc && Array.isArray(tc.items))
          ? tc.items.map(function(it) { return it && it.str ? (it.hasEOL ? it.str + "\n" : it.str) : ""; }).join(" ").replace(/\s+\n/g, "\n").trim()
          : "";
        if (text) pages.push({ page: p, text: text });
        extractTimer = setTimeout(step, 18);
      }).catch(function() {
        if (token === initSeq) extractTimer = setTimeout(step, 18);
      });
    }
    extractTimer = setTimeout(step, 80);
  }

  async function runFind(query, stepDelta) {
    var clean = String(query || "").trim();
    var token = initSeq;
    if (!clean) {
      findSeq++;
      findQuery = "";
      findHits = [];
      findCursor = -1;
      pageStates.forEach(function(_, p) { refreshTextHighlights(p, false); });
      postDoc({ type: "yi-pdf-find-state", total: 0, current: 0, page: activePage });
      return;
    }
    if (clean !== findQuery) {
      var myFindSeq = ++findSeq;
      if (!pdfDoc) return;
      var needle = clean.toLowerCase();
      var limitPages = Math.min(pdfDoc.numPages, 400);
      var localHits = [];
      for (var p = 1; p <= limitPages; p++) {
        if (token !== initSeq || myFindSeq !== findSeq || !pdfDoc) return;
        var tc = pageTextCache.get(p);
        if (!tc) {
          try {
            var pg = await pdfDoc.getPage(p);
            tc = await pg.getTextContent();
            if (token !== initSeq || myFindSeq !== findSeq) return;
          } catch (e) { continue; }
        }
        var items = (tc && tc.items) || [];
        for (var i = 0; i < items.length; i++) {
          var s = items[i] && items[i].str ? items[i].str.toLowerCase() : "";
          if (!s) continue;
          var pos = 0;
          while (pos <= s.length - needle.length) {
            var hit = s.indexOf(needle, pos);
            if (hit < 0) break;
            localHits.push({ page: p, itemIdx: i, offset: hit });
            pos = hit + needle.length;
            if (localHits.length >= 2000) break;
          }
          if (localHits.length >= 2000) break;
        }
        if (localHits.length >= 2000) break;
      }
      if (token !== initSeq || myFindSeq !== findSeq) return;
      findQuery = clean;
      findHits = localHits;
      findCursor = localHits.length > 0 ? 0 : -1;
    } else if (findHits.length > 0 && stepDelta) {
      findCursor = (findCursor + stepDelta + findHits.length) % findHits.length;
    }
    pageStates.forEach(function(_, p) { refreshTextHighlights(p, false); });
    if (findHits.length > 0 && findCursor >= 0) {
      var curHit = findHits[findCursor];
      scrollToPage(curHit.page, { smooth: false });
      postDoc({
        type: "yi-pdf-find-state",
        total: findHits.length,
        current: findCursor + 1,
        page: curHit.page
      });
    } else {
      postDoc({ type: "yi-pdf-find-state", total: 0, current: 0, page: activePage });
    }
  }

  function offsetInsideSpan(span, container, offset) {
    if (container === span) {
      var acc = 0;
      for (var i = 0; i < Math.min(offset, span.childNodes.length); i++) {
        acc += (span.childNodes[i].textContent || "").length;
      }
      return acc;
    }
    var total = 0;
    var walker = document.createTreeWalker(span, NodeFilter.SHOW_TEXT);
    var node;
    while ((node = walker.nextNode())) {
      if (node === container) {
        return total + Math.max(0, Math.min(offset, (node.textContent || "").length));
      }
      total += (node.textContent || "").length;
    }
    return total;
  }

  function findSpanAncestor(node) {
    var cur = node;
    while (cur && cur !== scroller) {
      if (cur.nodeType === 1 && cur.classList && cur.classList.contains("tl-span")) return cur;
      cur = cur.parentNode;
    }
    return null;
  }

  function emitCurrentSelection() {
    if (currentTool === "rect") return;
    var sel = window.getSelection();
    if (!sel || sel.isCollapsed || sel.rangeCount === 0) {
      postDoc({ type: "yi-pdf-selection", page: activePage, selection: null, text: "" });
      return;
    }
    var text = sel.toString().trim();
    if (!text) {
      postDoc({ type: "yi-pdf-selection", page: activePage, selection: null, text: "" });
      return;
    }
    var range = sel.getRangeAt(0);
    var sSpan = findSpanAncestor(range.startContainer);
    var eSpan = findSpanAncestor(range.endContainer);
    if (!sSpan || !eSpan) return;
    var sPage = Number(sSpan.getAttribute("data-page")) || activePage;
    var ePage = Number(eSpan.getAttribute("data-page")) || sPage;
    // Cross-page selections cannot be expressed as a single-page `#selection=` tuple without corruption
    if (sPage !== ePage) {
      postDoc({ type: "yi-pdf-selection", page: sPage, selection: null, text: "" });
      return;
    }
    var beginIdx = Number(sSpan.getAttribute("data-idx"));
    var endIdx = Number(eSpan.getAttribute("data-idx"));
    if (!Number.isInteger(beginIdx) || !Number.isInteger(endIdx)) return;
    var beginOff = offsetInsideSpan(sSpan, range.startContainer, range.startOffset);
    var endOff = offsetInsideSpan(eSpan, range.endContainer, range.endOffset);
    postDoc({
      type: "yi-pdf-selection",
      page: sPage,
      selection: [beginIdx, beginOff, endIdx, endOff],
      text: text
    });
  }

  document.addEventListener("mouseup", function() {
    setTimeout(emitCurrentSelection, 10);
  });
  document.addEventListener("keyup", function(ev) {
    if (ev.shiftKey) setTimeout(emitCurrentSelection, 10);
  });

  // Rect crop drag handling on page slots
  var cropDrag = null;
  scroller.addEventListener("pointerdown", function(ev) {
    if (currentTool !== "rect" || ev.button !== 0 || mode !== "full") return;
    var slot = ev.target && ev.target.closest ? ev.target.closest(".page-slot") : null;
    if (!slot) return;
    var pageNum = Number(slot.getAttribute("data-page"));
    var st = pageStates.get(pageNum);
    if (!st || !st.viewport) return;
    ev.preventDefault();
    var sr = slot.getBoundingClientRect();
    var sx = Math.max(0, Math.min(sr.width, ev.clientX - sr.left));
    var sy = Math.max(0, Math.min(sr.height, ev.clientY - sr.top));
    var draft = document.createElement("div");
    draft.className = "rect-draft";
    draft.style.left = sx + "px";
    draft.style.top = sy + "px";
    draft.style.width = "0px";
    draft.style.height = "0px";
    slot.appendChild(draft);
    cropDrag = { slot: slot, pageNum: pageNum, vp: st.viewport, sx: sx, sy: sy, cx: sx, cy: sy, draft: draft };
  });

  window.addEventListener("pointermove", function(ev) {
    if (!cropDrag) return;
    var sr = cropDrag.slot.getBoundingClientRect();
    var cx = Math.max(0, Math.min(sr.width, ev.clientX - sr.left));
    var cy = Math.max(0, Math.min(sr.height, ev.clientY - sr.top));
    cropDrag.cx = cx;
    cropDrag.cy = cy;
    var x = Math.min(cropDrag.sx, cx);
    var y = Math.min(cropDrag.sy, cy);
    var w = Math.abs(cx - cropDrag.sx);
    var h = Math.abs(cy - cropDrag.sy);
    cropDrag.draft.style.left = x + "px";
    cropDrag.draft.style.top = y + "px";
    cropDrag.draft.style.width = w + "px";
    cropDrag.draft.style.height = h + "px";
  });

  function finishCropDrag(commit) {
    if (!cropDrag) return;
    var d = cropDrag;
    cropDrag = null;
    d.draft.remove();
    if (!commit) return;
    if (Math.abs(d.cx - d.sx) < 8 || Math.abs(d.cy - d.sy) < 8) return;
    var p1 = d.vp.convertToPdfPoint(d.sx, d.sy);
    var p2 = d.vp.convertToPdfPoint(d.cx, d.cy);
    var rect = [
      Math.round(Math.min(p1[0], p2[0])),
      Math.round(Math.min(p1[1], p2[1])),
      Math.round(Math.max(p1[0], p2[0])),
      Math.round(Math.max(p1[1], p2[1]))
    ];
    if (rect[2] - rect[0] >= 4 && rect[3] - rect[1] >= 4) {
      targetRect = rect;
      targetRectPage = d.pageNum;
      updateRectFocusOverlay(d.slot, d.vp, d.pageNum);
      postDoc({ type: "yi-pdf-rect", page: d.pageNum, rect: rect });
    }
  }
  window.addEventListener("pointerup", function() { finishCropDrag(true); });
  window.addEventListener("pointercancel", function() { finishCropDrag(false); });

  window.addEventListener("keydown", function(ev) {
    if ((ev.ctrlKey || ev.metaKey) && ev.key && ev.key.toLowerCase() === "f") {
      ev.preventDefault();
      postDoc({ type: "yi-pdf-open-find" });
    } else if (ev.key === "Escape") {
      finishCropDrag(false);
      postDoc({ type: "yi-pdf-escape" });
    }
  });

  // Track visible active page while scrolling in full mode
  var scrollTrackTimer = null;
  scroller.addEventListener("scroll", function() {
    if (mode !== "full" || pageSlots.length === 0) return;
    if (scrollTrackTimer) return;
    scrollTrackTimer = setTimeout(function() {
      scrollTrackTimer = null;
      var mid = scroller.scrollTop + scroller.clientHeight * 0.35;
      var best = activePage;
      for (var i = 0; i < pageSlots.length; i++) {
        var el = pageSlots[i];
        if (el.offsetTop <= mid) best = i + 1;
        else break;
      }
      if (best !== activePage) {
        activePage = best;
        postDoc({ type: "yi-pdf-page-change", page: best });
      }
    }, 80);
  });

  async function initPdf(msg) {
    var token = ++initSeq;
    docSeq = typeof msg.docSeq === "number" ? msg.docSeq : 0;
    cleanupDoc();
    mode = msg.mode === "embed" ? "embed" : "full";
    document.body.classList.toggle("dark", msg.theme === "dark");
    document.body.classList.toggle("mode-embed", mode === "embed");
    currentScaleMode = msg.scale && msg.scale !== "fit" ? "fixed" : "fit";
    currentScale = typeof msg.scale === "number" ? msg.scale : 1.0;
    activePage = Math.max(1, Math.floor(msg.initialPage || 1));
    targetSelection = Array.isArray(msg.selection) && msg.selection.length === 4 ? msg.selection : null;
    targetSelectionPage = targetSelection ? activePage : 0;
    targetRect = Array.isArray(msg.rect) && msg.rect.length === 4 ? msg.rect : null;
    targetRectPage = targetRect ? activePage : 0;
    findQuery = "";
    lastObservedWidth = Math.round(document.body.clientWidth || window.innerWidth || 0);
    clearStatus("Loading PDF…");

    try {
      if (!pdfjsLib) {
        if (!msg.pdfJsCode || !msg.workerCode) throw new Error("Missing offline PDF.js runtime");
        libBlobUrl = URL.createObjectURL(new Blob([msg.pdfJsCode], { type: "text/javascript" }));
        workerBlobUrl = URL.createObjectURL(new Blob([msg.workerCode], { type: "text/javascript" }));
        pdfjsLib = await import(libBlobUrl);
        if (token !== initSeq) return;
        pdfjsLib.GlobalWorkerOptions.workerSrc = workerBlobUrl;
      }

      class BridgeRangeTransport extends pdfjsLib.PDFDataRangeTransport {
        constructor(length, initialData, progressiveDone) {
          super(length, initialData || null, Boolean(progressiveDone));
        }
        requestDataRange(begin, end) {
          requestParentAsset("yi-pdf-range-req", { begin: begin, end: end })
            .then(function(buf) {
              if (token !== initSeq) return;
              if (!buf || (end > begin && buf.byteLength === 0)) {
                throw new Error("Empty PDF byte range response");
              }
              this.onDataRange(begin, new Uint8Array(buf));
            }.bind(this))
            .catch(function(err) {
              if (token !== initSeq) return;
              destroyLoadingAndWorker();
              var msgStr = String(err && err.message ? err.message : err);
              clearStatus(msgStr);
              postDoc({ type: "yi-pdf-error", message: msgStr });
            });
        }
      }

      class BridgeCMapReaderFactory {
        constructor(opts) {
          this.isCompressed = opts && typeof opts.isCompressed === "boolean" ? opts.isCompressed : true;
        }
        async fetch(opts) {
          var buf = await requestParentAsset("yi-pdf-cmap-req", { name: opts && opts.name ? opts.name : "" });
          if (!buf) throw new Error("Missing CMap: " + (opts && opts.name));
          return { cMapData: new Uint8Array(buf), isCompressed: this.isCompressed };
        }
      }

      class BridgeStandardFontDataFactory {
        async fetch(opts) {
          var buf = await requestParentAsset("yi-pdf-font-req", { filename: opts && opts.filename ? opts.filename : "" });
          if (!buf) throw new Error("Missing standard font: " + (opts && opts.filename));
          return new Uint8Array(buf);
        }
      }

      var totalLength = Number(msg.totalLength) || 0;
      if (totalLength <= 0) throw new Error("Empty PDF stream");
      var rangeChunkSize = Math.max(65536, Math.min(524288, Number(msg.chunkSize) || 262144));
      var initialBytes = null;
      var progressiveDone = false;
      if (totalLength <= rangeChunkSize) {
        var firstBuf = await requestParentAsset("yi-pdf-range-req", { begin: 0, end: totalLength });
        if (token !== initSeq) return;
        if (!firstBuf || firstBuf.byteLength === 0) throw new Error("Empty PDF byte range response");
        initialBytes = new Uint8Array(firstBuf);
        progressiveDone = initialBytes.byteLength >= totalLength;
      }
      var transport = new BridgeRangeTransport(totalLength, initialBytes, progressiveDone);

      // Instantiate direct module Worker and WAIT for its initial "ready" message BEFORE handing
      // it to PDFWorker({ port }). PDFWorker._initializeFromPort() skips the ready handshake and
      // sends GetDocRequest immediately, which would otherwise be dropped before pdf.worker.mjs
      // finishes evaluating its ES module top-level and attaching self.onmessage.
      var pdfWorkerOpt = undefined;
      if (workerBlobUrl && typeof Worker !== "undefined" && typeof pdfjsLib.PDFWorker === "function") {
        var rawW = null;
        var myCancel = null;
        try {
          rawW = new Worker(workerBlobUrl, { type: "module" });
          activeRawWorker = rawW;
          await new Promise(function(resolve, reject) {
            var done = false;
            var timer = setTimeout(function() {
              finish(new Error("PDF worker startup timeout"));
            }, 8000);
            function finish(err) {
              if (done) return;
              done = true;
              clearTimeout(timer);
              rawW.removeEventListener("message", onMsg);
              rawW.removeEventListener("error", onErr);
              if (cancelWorkerStartup === myCancel) cancelWorkerStartup = null;
              if (err) reject(err);
              else resolve();
            }
            function onMsg(ev) {
              var d = ev && ev.data;
              if (d && d.action === "ready") finish(null);
            }
            function onErr(ev) {
              finish(new Error((ev && ev.message) || "PDF worker failed to initialize"));
            }
            myCancel = function() {
              finish(new Error("PDF worker startup cancelled"));
            };
            cancelWorkerStartup = myCancel;
            rawW.addEventListener("message", onMsg);
            rawW.addEventListener("error", onErr);
          });
          if (token !== initSeq) {
            if (rawW) { try { rawW.terminate(); } catch (e0) {} }
            if (activeRawWorker === rawW) activeRawWorker = null;
            return;
          }
          activeWorker = new pdfjsLib.PDFWorker({ port: activeRawWorker });
          pdfWorkerOpt = activeWorker;
        } catch (e) {
          if (cancelWorkerStartup === myCancel) cancelWorkerStartup = null;
          if (rawW) { try { rawW.terminate(); } catch (e2) {} }
          if (activeRawWorker === rawW) activeRawWorker = null;
          if (token !== initSeq) return;
          activeWorker = null;
          pdfWorkerOpt = undefined;
        }
      }

      var docParams = {
        range: transport,
        rangeChunkSize: rangeChunkSize,
        isEvalSupported: false,
        useWorkerFetch: false,
        disableAutoFetch: true,
        disableStream: true,
        cMapUrl: "bridge://cmaps/",
        cMapPacked: true,
        standardFontDataUrl: "bridge://fonts/",
        CMapReaderFactory: BridgeCMapReaderFactory,
        StandardFontDataFactory: BridgeStandardFontDataFactory
      };
      if (pdfWorkerOpt) docParams.worker = pdfWorkerOpt;

      var loadingTask = pdfjsLib.getDocument(docParams);
      activeLoadingTask = loadingTask;
      var doc = await loadingTask.promise;
      if (activeLoadingTask === loadingTask) activeLoadingTask = null;
      if (token !== initSeq) {
        try { void doc.destroy(); } catch (e) {}
        return;
      }
      pdfDoc = doc;
      activePage = Math.max(1, Math.min(doc.numPages, activePage));
      if (targetSelection) targetSelectionPage = activePage;
      if (targetRect) targetRectPage = activePage;

      var outline = [];
      if (mode === "full") {
        try {
          var rawOutline = await doc.getOutline();
          if (token === initSeq && rawOutline) {
            outline = await resolveOutlineItems(rawOutline, 0, { remaining: MAX_OUTLINE_NODES });
          }
        } catch (e) {}
      }
      if (token !== initSeq) return;
      postDoc({ type: "yi-pdf-meta", numPages: doc.numPages, outline: outline });

      clearStatus("");
      var samplePage = await doc.getPage(activePage);
      if (token !== initSeq) return;
      var sampleVp = samplePage.getViewport({ scale: 1 });
      var initScale = computeScaleForPage(sampleVp.width);
      var estW = Math.ceil(sampleVp.width * initScale);
      var estH = Math.ceil(sampleVp.height * initScale);

      if (mode === "embed") {
        var single = document.createElement("div");
        single.className = "page-slot";
        single.setAttribute("data-page", String(activePage));
        single.style.width = estW + "px";
        single.style.height = estH + "px";
        var tl = document.createElement("div");
        tl.className = "text-layer";
        single.appendChild(tl);
        scroller.appendChild(single);
        embedSlot = single;
        await renderPageSlot(activePage, token);
      } else {
        pageSlots = [];
        var frag = document.createDocumentFragment();
        for (var p = 1; p <= doc.numPages; p++) {
          var slot = document.createElement("div");
          slot.className = "page-slot";
          slot.setAttribute("data-page", String(p));
          slot.style.width = estW + "px";
          slot.style.height = estH + "px";
          var tl = document.createElement("div");
          tl.className = "text-layer";
          var pill = document.createElement("span");
          pill.className = "page-num-pill";
          pill.textContent = p + " / " + doc.numPages;
          slot.appendChild(tl);
          slot.appendChild(pill);
          frag.appendChild(slot);
          pageSlots.push(slot);
        }
        scroller.appendChild(frag);
        observer = new IntersectionObserver(function(entries) {
          for (var i = 0; i < entries.length; i++) {
            if (!entries[i].isIntersecting) continue;
            var pg = Number(entries[i].target.getAttribute("data-page"));
            var st = pageStates.get(pg);
            if (!st || (!st.rendering && st.renderedScale === 0)) {
              void renderPageSlot(pg, token);
            }
          }
        }, { root: scroller, rootMargin: "450px 0px" });
        for (var j = 0; j < pageSlots.length; j++) observer.observe(pageSlots[j]);

        scrollToPage(activePage, { smooth: false });
        if (msg.searchQuery) {
          void runFind(msg.searchQuery, 0);
        }
      }

      if (msg.extractText) {
        scheduleTextExtraction(token);
      }
    } catch (err) {
      if (token !== initSeq) return;
      destroyLoadingAndWorker();
      var msgStr = String(err && err.message ? err.message : err);
      clearStatus(msgStr);
      postDoc({ type: "yi-pdf-error", message: msgStr });
    }
  }

  window.addEventListener("message", function(ev) {
    if (ev.source !== window.parent) return;
    var d = ev && ev.data;
    if (!d || typeof d !== "object") return;
    if (channelId && d.channelId !== channelId) return;
    if (!channelId && typeof d.channelId === "string" && d.channelId) channelId = d.channelId;

    if (d.type === "yi-pdf-range-res" || d.type === "yi-pdf-cmap-res" || d.type === "yi-pdf-font-res") {
      var p = pendingReqs.get(d.reqId);
      if (!p) return;
      pendingReqs.delete(d.reqId);
      if (d.error) p.reject(new Error(d.error));
      else p.resolve(d.data || null);
      return;
    }

    if (d.type === "yi-pdf-init") {
      void initPdf(d);
    } else if (d.type === "yi-pdf-theme") {
      document.body.classList.toggle("dark", d.theme === "dark");
    } else if (d.type === "yi-pdf-nav" && pdfDoc) {
      var nextPage = Math.max(1, Math.min(pdfDoc.numPages, Math.floor(d.page || 1)));
      if (Array.isArray(d.selection) && d.selection.length === 4) {
        targetSelection = d.selection;
        targetSelectionPage = nextPage;
      } else if (d.clearSelection) {
        targetSelection = null;
        targetSelectionPage = 0;
      }
      if (Array.isArray(d.rect) && d.rect.length === 4) {
        targetRect = d.rect;
        targetRectPage = nextPage;
      } else if (d.clearRect) {
        targetRect = null;
        targetRectPage = 0;
      }
      scrollToPage(nextPage, { smooth: true });
    } else if (d.type === "yi-pdf-scale" && pdfDoc) {
      if (d.scale === "fit") {
        currentScaleMode = "fit";
      } else if (typeof d.scale === "number" && Number.isFinite(d.scale)) {
        currentScaleMode = "fixed";
        currentScale = Math.max(0.4, Math.min(3.0, d.scale));
      }
      void rerenderAll();
    } else if (d.type === "yi-pdf-tool") {
      currentTool = d.tool === "rect" ? "rect" : "select";
      document.body.classList.toggle("tool-rect", currentTool === "rect");
    } else if (d.type === "yi-pdf-find" && pdfDoc) {
      void runFind(d.query || "", d.step || 0);
    }
  });

  var q = new URLSearchParams(window.location.search);
  channelId = q.get("ch") || "";
  if (channelId) {
    post({ type: "yi-pdf-ready", channelId: channelId });
  }
})();
</script>
</body>
</html>"##;

/// Render the persistent read-only offline PDF.js sandbox shell HTML (`_pdf-shell/viewer.html`).
pub fn render_pdf_shell() -> Vec<u8> {
    PDF_SHELL_TEMPLATE
        .replace("__META_CSP__", pdf_shell_meta_csp())
        .into_bytes()
}
