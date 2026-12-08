// Silent offscreen Excalidraw renderer for `yi_notes` AI board tools (`patch_board`, `create_board`).
// Listens to local `notes.boardRender` hub events, executes semantic patches or Mermaid/structured
// creation via Excalidraw's own layout & PNG metadata encoder (`exportEmbedScene: true`), and replies
// via `notes.boardRenderResult` so `.excalidraw.png` pixels and embedded vector scenes stay 100% synced.

import { isAppDark } from '../../theme';
import { hubCall } from '../../transport';
import {
  applySemanticBoardOps,
  buildStructuredBoardSkeletons,
  type BoardElementLike,
  type BoardPatchOp,
  type StructuredArrowSpec,
  type StructuredNodeSpec,
} from './boardPatch';
import { mermaidToExcalidrawSkeletonsAsync, type ExcalidrawSkeleton } from './diagramTemplates';

// Ensure Excalidraw loads bundled fonts locally even if ExcalidrawModal has never been opened yet
if (typeof window !== 'undefined') {
  (window as Window & { EXCALIDRAW_ASSET_PATH?: string }).EXCALIDRAW_ASSET_PATH = './excalidraw-assets/';
}

interface BoardRenderPayload {
  mode?: 'patch' | 'create';
  vaultId?: string;
  relPath?: string;
  sourceBase64?: string;
  ops?: BoardPatchOp[] | null;
  replaceMermaid?: string | null;
  mermaid?: string | null;
  nodes?: StructuredNodeSpec[] | null;
  arrows?: StructuredArrowSpec[] | null;
  theme?: 'light' | 'dark' | null;
}

const seenReqIds = new Set<string>();
let renderQueue: Promise<void> = Promise.resolve();

function base64ToBlob(b64: string, mime = 'image/png'): Blob {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return new Blob([bytes], { type: mime });
}

function blobToBase64(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const s = typeof reader.result === 'string' ? reader.result : '';
      const comma = s.indexOf(',');
      if (comma < 0) reject(new Error('Failed to encode rendered whiteboard PNG'));
      else resolve(s.slice(comma + 1));
    };
    reader.onerror = () => reject(reader.error ?? new Error('FileReader error'));
    reader.readAsDataURL(blob);
  });
}

function randomNonce(): number {
  return Math.floor(Math.random() * 2_000_000_000) + 1;
}

function bumpVersion(el: BoardElementLike) {
  const prev = typeof el.version === 'number' ? el.version : 1;
  el.version = prev + 1;
  el.versionNonce = randomNonce();
  el.updated = Date.now();
}

function arrowMidpoint(el: BoardElementLike): [number, number] {
  const pts = Array.isArray(el.points) && el.points.length >= 2 ? el.points : [[0, 0], [el.width, el.height]];
  let totalLen = 0;
  const segs: number[] = [];
  for (let i = 1; i < pts.length; i++) {
    const len = Math.hypot(pts[i][0] - pts[i - 1][0], pts[i][1] - pts[i - 1][1]);
    segs.push(len);
    totalLen += len;
  }
  const half = totalLen / 2;
  let acc = 0;
  for (let i = 0; i < segs.length; i++) {
    if (acc + segs[i] >= half && segs[i] > 0) {
      const t = (half - acc) / segs[i];
      const p0 = pts[i];
      const p1 = pts[i + 1];
      return [el.x + p0[0] + (p1[0] - p0[0]) * t, el.y + p0[1] + (p1[1] - p0[1]) * t];
    }
    acc += segs[i];
  }
  const last = pts[pts.length - 1];
  return [el.x + last[0] / 2, el.y + last[1] / 2];
}

function isBindableShape(type: string): boolean {
  return type === 'rectangle' || type === 'diamond' || type === 'ellipse';
}

async function renderBoardRequest(payload: BoardRenderPayload): Promise<string> {
  const ex = await import('@excalidraw/excalidraw');
  const { THEME, convertToExcalidrawElements, exportToBlob, loadFromBlob } = ex;

  const convert = (skeletons: ExcalidrawSkeleton[]): BoardElementLike[] =>
    convertToExcalidrawElements(
      skeletons as Parameters<typeof convertToExcalidrawElements>[0],
      { regenerateIds: false },
    ) as unknown as BoardElementLike[];

  const measureTextElement = (
    text: string,
    opts: { fontSize?: number; fontFamily?: number; strokeColor?: string; textAlign?: string; verticalAlign?: string },
  ): BoardElementLike => {
    const [el] = convert([
      {
        type: 'text',
        x: 0,
        y: 0,
        text,
        fontSize: opts.fontSize ?? 14,
        fontFamily: opts.fontFamily ?? 2,
        strokeColor: opts.strokeColor ?? '#1e293b',
        textAlign: opts.textAlign ?? 'center',
        verticalAlign: opts.verticalAlign ?? 'middle',
      },
    ]);
    return el;
  };

  let finalElements: BoardElementLike[] = [];
  let appState: Record<string, unknown> = {};
  let files: Record<string, unknown> = {};
  let dark = isAppDark();

  if (payload.mode === 'patch') {
    const srcB64 = typeof payload.sourceBase64 === 'string' ? payload.sourceBase64 : '';
    if (!srcB64) throw new Error('Missing sourceBase64 for patch render');
    const restored = await loadFromBlob(base64ToBlob(srcB64), null, null);
    const restoredApp = (restored.appState ?? {}) as Record<string, unknown>;
    files = (restored.files ?? {}) as Record<string, unknown>;

    if (typeof restoredApp.exportWithDarkMode === 'boolean') {
      dark = restoredApp.exportWithDarkMode;
    } else if (typeof restoredApp.theme === 'string') {
      dark = restoredApp.theme === 'dark';
    }

    appState = {
      ...restoredApp,
      theme: dark ? THEME.DARK : THEME.LIGHT,
      viewBackgroundColor:
        typeof restoredApp.viewBackgroundColor === 'string' && restoredApp.viewBackgroundColor
          ? restoredApp.viewBackgroundColor
          : dark
            ? '#121212'
            : '#ffffff',
    };

    const replaceMermaid =
      typeof payload.replaceMermaid === 'string' ? payload.replaceMermaid.trim() : '';
    if (replaceMermaid) {
      const skeletons = await mermaidToExcalidrawSkeletonsAsync(replaceMermaid, { dark });
      finalElements = convert(skeletons);
    } else {
      const ops = Array.isArray(payload.ops) ? payload.ops : [];
      const srcElements = (restored.elements ?? []) as unknown as BoardElementLike[];
      const patched = applySemanticBoardOps(srcElements, ops, { dark });
      const kept = patched.keptElements;
      const keptById = new Map<string, BoardElementLike>();
      for (const el of kept) keptById.set(el.id, el);
      const bumpedIds = new Set<string>();
      const bumpOnce = (el: BoardElementLike) => {
        if (bumpedIds.has(el.id)) return;
        bumpedIds.add(el.id);
        bumpVersion(el);
      };

      // 1. Re-measure modified standalone text elements
      for (const tid of patched.reflowTextIds) {
        const el = keptById.get(tid);
        if (!el || el.type !== 'text' || typeof el.text !== 'string') continue;
        const m = measureTextElement(el.text, {
          fontSize: typeof el.fontSize === 'number' ? el.fontSize : 14,
          fontFamily: typeof el.fontFamily === 'number' ? el.fontFamily : 2,
          strokeColor: typeof el.strokeColor === 'string' ? el.strokeColor : dark ? '#f1f5f9' : '#1e293b',
          textAlign: typeof el.textAlign === 'string' ? el.textAlign : 'left',
          verticalAlign: typeof el.verticalAlign === 'string' ? el.verticalAlign : 'top',
        });
        el.width = m.width;
        el.height = m.height;
        bumpOnce(el);
      }

      // 2. Re-measure and re-center modified bound container labels
      for (const cid of patched.reflowContainerIds) {
        const container = keptById.get(cid);
        if (!container) continue;
        const boundText = kept.find((el) => el.type === 'text' && el.containerId === cid);
        if (!boundText || typeof boundText.text !== 'string') continue;
        const m = measureTextElement(boundText.text, {
          fontSize: typeof boundText.fontSize === 'number' ? boundText.fontSize : 14,
          fontFamily: typeof boundText.fontFamily === 'number' ? boundText.fontFamily : 2,
          strokeColor: typeof boundText.strokeColor === 'string' ? boundText.strokeColor : dark ? '#f1f5f9' : '#1e293b',
          textAlign: 'center',
          verticalAlign: 'middle',
        });
        boundText.width = m.width;
        boundText.height = m.height;
        if (isBindableShape(container.type)) {
          // Ensure container never clips real rendered font metrics
          const padX = container.type === 'diamond' ? 40 : 22;
          const padY = container.type === 'diamond' ? 32 : 16;
          if (m.width + padX > container.width || m.height + padY > container.height) {
            const cx = container.x + container.width / 2;
            const cy = container.y + container.height / 2;
            const nw = Math.max(container.width, Math.ceil(m.width + padX));
            const nh = Math.max(container.height, Math.ceil(m.height + padY));
            container.x = Math.round((cx - nw / 2) * 10) / 10;
            container.y = Math.round((cy - nh / 2) * 10) / 10;
            container.width = nw;
            container.height = nh;
          }
          boundText.x = Math.round((container.x + (container.width - m.width) / 2) * 10) / 10;
          boundText.y = Math.round((container.y + (container.height - m.height) / 2) * 10) / 10;
        } else if (container.type === 'arrow' || container.type === 'line') {
          const [mx, my] = arrowMidpoint(container);
          boundText.x = Math.round((mx - m.width / 2) * 10) / 10;
          boundText.y = Math.round((my - m.height / 2) * 10) / 10;
        }
        bumpOnce(container);
        bumpOnce(boundText);
      }

      // 3. Create bound text elements for existing containers that previously had no label
      const createdLabels: BoardElementLike[] = [];
      for (const nl of patched.newContainerLabels) {
        const container = keptById.get(nl.containerId);
        if (!container) continue;
        const txt = measureTextElement(nl.text, {
          fontSize: nl.fontSize,
          fontFamily: 2,
          strokeColor: nl.strokeColor,
          textAlign: 'center',
          verticalAlign: 'middle',
        });
        txt.containerId = container.id;
        txt.textAlign = 'center';
        txt.verticalAlign = 'middle';
        if (isBindableShape(container.type)) {
          txt.x = Math.round((container.x + (container.width - txt.width) / 2) * 10) / 10;
          txt.y = Math.round((container.y + (container.height - txt.height) / 2) * 10) / 10;
        } else if (container.type === 'arrow' || container.type === 'line') {
          const [mx, my] = arrowMidpoint(container);
          txt.x = Math.round((mx - txt.width / 2) * 10) / 10;
          txt.y = Math.round((my - txt.height / 2) * 10) / 10;
        }
        const prevBounds = Array.isArray(container.boundElements) ? container.boundElements : [];
        container.boundElements = [...prevBounds, { id: txt.id, type: 'text' }];
        bumpOnce(container);
        createdLabels.push(txt);
      }

      // 3b. Ensure all other mutated kept elements (e.g. frame.name, update_style, move, pruned bindings)
      // bump version/versionNonce so Excalidraw's element cache always re-renders them.
      for (const mid of patched.mutatedIds) {
        const el = keptById.get(mid);
        if (el) bumpOnce(el);
      }

      // 4. Convert new skeletons, injecting temporary stubs for referenced existing shapes so
      // Excalidraw computes real startBinding/endBinding and updates kept elements' boundElements.
      const addedElements: BoardElementLike[] = [];
      if (patched.newSkeletons.length > 0) {
        const newIds = new Set(
          patched.newSkeletons.map((s) => (typeof s.id === 'string' ? s.id : '')).filter(Boolean),
        );
        const stubIds = new Set<string>();
        const stubs: ExcalidrawSkeleton[] = [];
        const maybeAddStub = (refId: unknown) => {
          if (typeof refId !== 'string' || !refId || newIds.has(refId) || stubIds.has(refId)) return;
          const k = keptById.get(refId);
          if (!k || !isBindableShape(k.type)) return;
          stubIds.add(refId);
          stubs.push({
            id: k.id,
            type: k.type,
            x: k.x,
            y: k.y,
            width: k.width,
            height: k.height,
          });
        };
        for (const sk of patched.newSkeletons) {
          if (sk.type === 'arrow') {
            const startObj = sk.start as { id?: string } | undefined;
            const endObj = sk.end as { id?: string } | undefined;
            maybeAddStub(startObj?.id);
            maybeAddStub(endObj?.id);
          }
        }
        const converted = convert([...stubs, ...patched.newSkeletons]);
        for (const el of converted) {
          if (stubIds.has(el.id)) {
            const real = keptById.get(el.id);
            if (real && Array.isArray(el.boundElements) && el.boundElements.length > 0) {
              const existing = Array.isArray(real.boundElements) ? [...real.boundElements] : [];
              const seen = new Set(existing.map((b) => b.id));
              let changed = false;
              for (const b of el.boundElements) {
                if (!seen.has(b.id)) {
                  existing.push(b);
                  seen.add(b.id);
                  changed = true;
                }
              }
              if (changed) {
                real.boundElements = existing;
                bumpVersion(real);
              }
            }
            continue;
          }
          addedElements.push(el);
        }
      }

      finalElements = [...kept, ...createdLabels, ...addedElements];
    }
  } else {
    // mode === 'create'
    if (payload.theme === 'dark') dark = true;
    else if (payload.theme === 'light') dark = false;

    const mermaidCode = typeof payload.mermaid === 'string' ? payload.mermaid.trim() : '';
    let skeletons: ExcalidrawSkeleton[];
    if (mermaidCode) {
      skeletons = await mermaidToExcalidrawSkeletonsAsync(mermaidCode, { dark });
    } else {
      const nodes = Array.isArray(payload.nodes) ? payload.nodes : [];
      const arrows = Array.isArray(payload.arrows) ? payload.arrows : [];
      skeletons = buildStructuredBoardSkeletons(nodes, arrows, { dark });
    }
    finalElements = convert(skeletons);
    appState = {
      theme: dark ? THEME.DARK : THEME.LIGHT,
      viewBackgroundColor: dark ? '#121212' : '#ffffff',
      currentItemRoughness: 0,
      currentItemFontFamily: 2,
      currentItemStrokeWidth: 1.5,
    };
  }

  if (finalElements.length === 0) {
    throw new Error('Rendered whiteboard has no elements');
  }

  const blob = await exportToBlob({
    elements: finalElements as unknown as Parameters<typeof exportToBlob>[0]['elements'],
    appState: {
      ...appState,
      exportBackground: true,
      exportEmbedScene: true,
      exportWithDarkMode: dark,
    } as Parameters<typeof exportToBlob>[0]['appState'],
    files: files as Parameters<typeof exportToBlob>[0]['files'],
    mimeType: 'image/png',
    exportPadding: 24,
  });

  return blobToBase64(blob);
}

/**
 * Handle a local `notes.boardRender` hub event by silently rendering the updated/new `.excalidraw.png`
 * offscreen and returning the validated base64 PNG via `notes.boardRenderResult`.
 */
export function handleBoardRenderEvent(ev: Record<string, unknown>) {
  const reqId = typeof ev.reqId === 'string' ? ev.reqId : '';
  const payload = (ev.payload ?? null) as BoardRenderPayload | null;
  if (!reqId || !payload) return;
  if (seenReqIds.has(reqId)) return;
  seenReqIds.add(reqId);
  if (seenReqIds.size > 64) {
    const first = seenReqIds.values().next().value;
    if (first) seenReqIds.delete(first);
  }

  renderQueue = renderQueue
    .catch(() => {})
    .then(async () => {
      try {
        const dataBase64 = await renderBoardRequest(payload);
        await hubCall('notes.boardRenderResult', { reqId, ok: true, dataBase64 });
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        await hubCall('notes.boardRenderResult', { reqId, ok: false, error: message }).catch(() => {});
      }
    });
}
