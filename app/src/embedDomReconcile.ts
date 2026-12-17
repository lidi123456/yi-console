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
