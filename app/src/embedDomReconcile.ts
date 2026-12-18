// In-place DOM reconciliation for `ChatMarkdown` that NEVER detaches or moves already-connected
// portal host elements (`div.md-embed-portal`).
//
// Why this matters: per the HTML5 specification, removing an `<iframe>` from a connected `Document`
// (even synchronously inside the same tick via `placeholder.replaceWith(target)` + `root.replaceChildren(frag)`)
// immediately destroys its browsing context and triggers a full white-screen reload on re-insertion.
// Reconciling only the non-embed siblings around live portal anchors keeps running HTML/SVG sandboxes
// and playing `<video>`/`<audio>` elements completely alive with zero flicker during streaming.

function directChildOf(ancestor: Element, descendant: Node): ChildNode | null {
  let cur: Node | null = descendant;
  while (cur && cur.parentNode !== ancestor) {
    cur = cur.parentNode;
  }
  return cur && cur.parentNode === ancestor ? (cur as ChildNode) : null;
}

function syncElementAttrs(liveEl: Element, nextEl: Element): void {
  const nextNames = new Set<string>();
  for (const attr of Array.from(nextEl.attributes)) {
    nextNames.add(attr.name);
    if (liveEl.getAttribute(attr.name) !== attr.value) {
      liveEl.setAttribute(attr.name, attr.value);
    }
  }
  for (const attr of Array.from(liveEl.attributes)) {
    if (!nextNames.has(attr.name)) {
      liveEl.removeAttribute(attr.name);
    }
  }
}

interface AnchorPair {
  nextIdx: number;
  nextChild: ChildNode;
  liveChild: Element;
  isDirectTarget: boolean;
}

function materializeNode(node: ChildNode, livePlaceholderMap: Map<HTMLElement, HTMLElement>): ChildNode {
  if (node.nodeType === 1) {
    const direct = livePlaceholderMap.get(node as HTMLElement);
    if (direct) return direct;
    for (const [ph, target] of livePlaceholderMap) {
      if ((node as Element).contains(ph)) {
        ph.replaceWith(target);
      }
    }
  }
  return node;
}

function reconcileContainer(
  liveParent: Element,
  nextParent: DocumentFragment | Element,
  livePlaceholderMap: Map<HTMLElement, HTMLElement>,
  doc: Document,
): void {
  const liveIndex = new Map<ChildNode, number>();
  let idx = 0;
  for (let n = liveParent.firstChild; n; n = n.nextSibling) {
    liveIndex.set(n, idx++);
  }

  const nextChildren = Array.from(nextParent.childNodes);
  const anchors: AnchorPair[] = [];
  const usedLive = new Set<ChildNode>();
  let lastLiveIdx = -1;

  // Snapshot all live placeholders and target hosts so we never mistake a portal host itself for a wrapper element
  const allLivePairs = Array.from(livePlaceholderMap.entries());
  const liveTargets = new Set<Element>(livePlaceholderMap.values());

  for (let i = 0; i < nextChildren.length; i++) {
    const nextChild = nextChildren[i];
    if (nextChild.nodeType !== 1) continue;
    const nextEl = nextChild as HTMLElement;

    const directTarget = livePlaceholderMap.get(nextEl);
    if (directTarget) {
      const pos = liveIndex.get(directTarget);
      if (directTarget.parentNode === liveParent && pos !== undefined && pos > lastLiveIdx && !usedLive.has(directTarget)) {
        anchors.push({ nextIdx: i, nextChild, liveChild: directTarget, isDirectTarget: true });
        usedLive.add(directTarget);
        lastLiveIdx = pos;
      }
      continue;
    }

    // Check if this wrapper element (`<p>`, `<ul>`, `<li>`, `<blockquote>`, ...) contains live placeholders
    const insidePairs = allLivePairs.filter(([ph]) => nextEl.contains(ph));
    if (insidePairs.length === 0) continue;

    const anc = directChildOf(liveParent, insidePairs[0][1]);
    if (!anc || anc.nodeType !== 1) continue;
    const ancEl = anc as Element;
    // Never treat a portal host itself (e.g. `div.md-embed-portal`) as a mutable wrapper ancestor
    // if the new DOM wraps its placeholder inside another `<div>` (would wipe Portal children / throw HierarchyRequestError).
    if (liveTargets.has(ancEl)) continue;
    const pos = liveIndex.get(ancEl);
    if (
      ancEl.tagName !== nextEl.tagName ||
      pos === undefined ||
      pos <= lastLiveIdx ||
      usedLive.has(ancEl)
    ) {
      continue;
    }

    // All placeholders inside `nextEl` must map to targets inside `ancEl`
    const allInsideAnc = insidePairs.every(([, target]) => directChildOf(liveParent, target) === ancEl);
    if (!allInsideAnc) continue;

    // And no OTHER live target outside `insidePairs` may reside inside `ancEl` (prevents detaching a moved target)
    const insideTargets = new Set(insidePairs.map(([, t]) => t));
    const hasForeignLiveTarget = allLivePairs.some(([, t]) => !insideTargets.has(t) && ancEl.contains(t));
    if (hasForeignLiveTarget) continue;

    anchors.push({ nextIdx: i, nextChild, liveChild: ancEl, isDirectTarget: false });
    usedLive.add(ancEl);
    lastLiveIdx = pos;
  }

  let prevLive: ChildNode | null = null;
  let prevNextIdx = 0;

  for (const anchor of anchors) {
    // 1. Remove only non-anchor siblings strictly between `prevLive` and `anchor.liveChild`
    let cur = prevLive ? prevLive.nextSibling : liveParent.firstChild;
    while (cur && cur !== anchor.liveChild) {
      const next = cur.nextSibling;
      cur.remove();
      cur = next;
    }

    // 2. Insert new non-anchor siblings right BEFORE `anchor.liveChild` (never touching `anchor.liveChild`)
    if (prevNextIdx < anchor.nextIdx) {
      const seg = doc.createDocumentFragment();
      for (let j = prevNextIdx; j < anchor.nextIdx; j++) {
        seg.append(materializeNode(nextChildren[j], livePlaceholderMap));
      }
      liveParent.insertBefore(seg, anchor.liveChild);
    }

    // 3. Preserve direct portal targets untouched; recurse into matching wrapper ancestors
    if (!anchor.isDirectTarget) {
      syncElementAttrs(anchor.liveChild, anchor.nextChild as Element);
      reconcileContainer(anchor.liveChild, anchor.nextChild as Element, livePlaceholderMap, doc);
    }

    prevLive = anchor.liveChild;
    prevNextIdx = anchor.nextIdx + 1;
  }

  // Trailing segment after the last anchor
  let cur = prevLive ? prevLive.nextSibling : liveParent.firstChild;
  while (cur) {
    const next = cur.nextSibling;
    cur.remove();
    cur = next;
  }
  if (prevNextIdx < nextChildren.length) {
    const seg = doc.createDocumentFragment();
    for (let j = prevNextIdx; j < nextChildren.length; j++) {
      seg.append(materializeNode(nextChildren[j], livePlaceholderMap));
    }
    liveParent.append(seg);
  }
}

/** Reconcile `root` against `frag` while keeping already-connected portal targets in `targetsBySlot`
 *  permanently attached in place so live iframes never reload and playing media never interrupts. */
export function reconcileMarkdownWithPortals(
  root: HTMLElement,
  frag: DocumentFragment,
  placeholderSelector: string,
  getSlotKey: (placeholder: HTMLElement) => string | undefined,
  targetsBySlot: ReadonlyMap<string, HTMLElement>,
): void {
  const connectedTargets = new Map<string, HTMLElement>();
  for (const [slot, el] of targetsBySlot) {
    if (root.contains(el)) connectedTargets.set(slot, el);
  }

  const placeholders = Array.from(frag.querySelectorAll<HTMLElement>(placeholderSelector));
  if (connectedTargets.size === 0) {
    for (const ph of placeholders) {
      const slot = getSlotKey(ph);
      const target = slot ? targetsBySlot.get(slot) : undefined;
      if (target) ph.replaceWith(target);
    }
    root.replaceChildren(frag);
    return;
  }

  const livePlaceholderMap = new Map<HTMLElement, HTMLElement>();
  for (const ph of placeholders) {
    const slot = getSlotKey(ph);
    const target = slot ? targetsBySlot.get(slot) : undefined;
    if (!target) continue;
    if (slot && connectedTargets.has(slot)) {
      livePlaceholderMap.set(ph, target);
    } else {
      // Brand-new embed not yet mounted in `root`: replace inside `frag` before insertion
      ph.replaceWith(target);
    }
  }

  if (livePlaceholderMap.size === 0) {
    root.replaceChildren(frag);
    return;
  }

  reconcileContainer(root, frag, livePlaceholderMap, root.ownerDocument);
}

export interface PortalReconcileOpts {
  placeholderSelector: string;
  getSlotKey: (placeholder: HTMLElement) => string | undefined;
  targetsBySlot: ReadonlyMap<string, HTMLElement>;
}

export interface BlockReconcileResult {
  mutated: boolean;
  preservedPrefix: number;
}

function directChildByClass(parent: Element, cls: string): HTMLElement | null {
  for (let c = parent.firstChild; c; c = c.nextSibling) {
    if (c.nodeType === 1 && (c as Element).classList.contains(cls)) return c as HTMLElement;
  }
  return null;
}

function directChildByTag(parent: Element, tagUpper: string): HTMLElement | null {
  for (let c = parent.firstChild; c; c = c.nextSibling) {
    if (c.nodeType === 1 && (c as Element).tagName.toUpperCase() === tagUpper) return c as HTMLElement;
  }
  return null;
}

function codeLangFromPre(pre: Element): string {
  const code = directChildByTag(pre, 'CODE') ?? pre.querySelector?.('code') ?? null;
  const cls = code?.className ?? '';
  const m = /\blanguage-([a-z0-9_+#.-]+)\b/i.exec(cls);
  return m ? m[1].toLowerCase() : '';
}

function hasConnectedPortalFrom(
  root: HTMLElement,
  startIdx: number,
  targetsBySlot: ReadonlyMap<string, HTMLElement>,
): boolean {
  if (targetsBySlot.size === 0) return false;
  for (let i = startIdx; i < root.childNodes.length; i++) {
    const child = root.childNodes[i];
    if (child.nodeType !== 1) continue;
    const el = child as Element;
    for (const target of targetsBySlot.values()) {
      if (el === target || el.contains(target)) return true;
    }
  }
  return false;
}

function materializePlaceholdersInNodes(
  nodes: readonly ChildNode[],
  root: HTMLElement,
  portalOpts: PortalReconcileOpts | null,
): ChildNode[] {
  if (!portalOpts || portalOpts.targetsBySlot.size === 0) return [...nodes];
  return nodes.map((node) => {
    if (node.nodeType !== 1) return node;
    const el = node as HTMLElement;
    if (el.matches?.(portalOpts.placeholderSelector)) {
      const slot = portalOpts.getSlotKey(el);
      const target = slot ? portalOpts.targetsBySlot.get(slot) : undefined;
      if (target && !root.contains(target)) return target;
      return node;
    }
    for (const ph of Array.from(el.querySelectorAll<HTMLElement>(portalOpts.placeholderSelector))) {
      const slot = portalOpts.getSlotKey(ph);
      const target = slot ? portalOpts.targetsBySlot.get(slot) : undefined;
      if (target && !root.contains(target)) ph.replaceWith(target);
    }
    return node;
  });
}

/**
 * Incrementally reconcile top-level Markdown blocks in `root` against `frag`:
 * - Unchanged leading blocks (`prevFingerprints[i] === nextFingerprints[i]`) stay untouched in place,
 *   preserving fitted tables, decoded images, KaTeX trees, hover states, and horizontal scroll offsets.
 * - When the actively streaming tail block is a `<table>` or `<pre>` already wrapped in `.md-table-wrap`
 *   or `.md-code-wrap`, updates only the inner `<table>` / `<pre>` so wrapper chrome and `scrollLeft` survive.
 * - Whenever any connected portal target resides at or after the divergence point (or on full invalidation),
 *   delegates to `reconcileMarkdownWithPortals` so live iframes/media are never detached.
 */
export function reconcileMarkdownBlocks(
  root: HTMLElement,
  frag: DocumentFragment,
  prevFingerprints: readonly string[],
  nextFingerprints: readonly string[],
  canReusePrefix: boolean,
  portalOpts: PortalReconcileOpts | null,
  onBeforeTableReplace?: (scroll: HTMLElement, scrollLeft: number) => void,
): BlockReconcileResult {
  const canReuse = canReusePrefix && root.childNodes.length === prevFingerprints.length;
  let prefix = 0;
  if (canReuse) {
    const limit = Math.min(prevFingerprints.length, nextFingerprints.length);
    while (prefix < limit && prevFingerprints[prefix] === nextFingerprints[prefix]) {
      prefix++;
    }
    if (prefix === prevFingerprints.length && prefix === nextFingerprints.length) {
      return { mutated: false, preservedPrefix: prefix };
    }
  }

  if (portalOpts && (!canReuse || hasConnectedPortalFrom(root, prefix, portalOpts.targetsBySlot))) {
    reconcileMarkdownWithPortals(
      root,
      frag,
      portalOpts.placeholderSelector,
      portalOpts.getSlotKey,
      portalOpts.targetsBySlot,
    );
    return { mutated: true, preservedPrefix: 0 };
  }

  if (!canReuse) {
    root.replaceChildren(frag);
    return { mutated: true, preservedPrefix: 0 };
  }

  const nextNodes = Array.from(frag.childNodes);
  const tailNodes = materializePlaceholdersInNodes(nextNodes.slice(prefix), root, portalOpts);
  const liveTail = root.childNodes[prefix];
  const nextTail = tailNodes[0];

  // Preserve `.md-table-wrap` + `.md-table-scroll` (hover actions & horizontal scrollLeft) while rows stream in
  if (
    liveTail &&
    nextTail &&
    liveTail.nodeType === 1 &&
    nextTail.nodeType === 1 &&
    (liveTail as Element).classList.contains('md-table-wrap') &&
    (nextTail as Element).tagName.toUpperCase() === 'TABLE'
  ) {
    const scroll = directChildByClass(liveTail as Element, 'md-table-scroll');
    const prevTable = scroll ? directChildByTag(scroll, 'TABLE') : null;
    if (scroll && prevTable) {
      const savedLeft = scroll.scrollLeft;
      if (savedLeft > 0) onBeforeTableReplace?.(scroll, savedLeft);
      prevTable.replaceWith(nextTail);
      while (liveTail.nextSibling) liveTail.nextSibling.remove();
      if (tailNodes.length > 1) {
        const rest = root.ownerDocument.createDocumentFragment();
        for (let i = 1; i < tailNodes.length; i++) rest.append(tailNodes[i]);
        root.append(rest);
      }
      return { mutated: true, preservedPrefix: prefix };
    }
  }

  // Preserve `.md-code-wrap` (language header, hover copy button, horizontal scrollLeft) while code streams in
  if (
    liveTail &&
    nextTail &&
    liveTail.nodeType === 1 &&
    nextTail.nodeType === 1 &&
    (liveTail as Element).classList.contains('md-code-wrap') &&
    (nextTail as Element).tagName.toUpperCase() === 'PRE'
  ) {
    const prevPre = directChildByTag(liveTail as Element, 'PRE');
    const head = directChildByClass(liveTail as Element, 'md-code-head');
    const prevLang = (head?.textContent ?? '').trim().toLowerCase();
    const nextLang = codeLangFromPre(nextTail as Element);
    if (prevPre && prevLang === nextLang) {
      const savedLeft = prevPre.scrollLeft;
      prevPre.replaceWith(nextTail);
      if (savedLeft > 0) (nextTail as HTMLElement).scrollLeft = savedLeft;
      while (liveTail.nextSibling) liveTail.nextSibling.remove();
      if (tailNodes.length > 1) {
        const rest = root.ownerDocument.createDocumentFragment();
        for (let i = 1; i < tailNodes.length; i++) rest.append(tailNodes[i]);
        root.append(rest);
      }
      return { mutated: true, preservedPrefix: prefix };
    }
  }

  while (root.childNodes.length > prefix && root.lastChild) {
    root.lastChild.remove();
  }
  if (tailNodes.length > 0) {
    const seg = root.ownerDocument.createDocumentFragment();
    for (const node of tailNodes) seg.append(node);
    root.append(seg);
  }
  return { mutated: true, preservedPrefix: prefix };
}
