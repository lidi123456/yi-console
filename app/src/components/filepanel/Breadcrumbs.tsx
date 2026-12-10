import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useBack } from '../../back';
import { getT } from '../../i18n';
import { errorToast } from '../../store';
import { rpc } from '../../transport';
import type { DirEntry } from '../../types';
import { useAiBrowserBusy } from '../AiBrowser';
import { Icon } from '../Icon';
import { Rows } from './TreeRows';
import { baseName, flatten, join, norm, sepOf, type GitInfo } from './utils';

const tx = getT('filePanel');

/** Path above the editor: clicking a directory pops up the tree at that level. */
export function Breadcrumbs({
  hostId,
  root,
  path,
  hidden,
  git,
  dirty,
  visible = true,
  onOpen,
}: {
  hostId: string;
  root: string;
  path: string;
  hidden: boolean;
  git: GitInfo | null;
  dirty: boolean;
  visible?: boolean;
  onOpen: (p: string) => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [pop, setPop] = useState<{ dir: string; x: number; y: number } | null>(null);
  useBack(visible && !!pop, () => setPop(null));
  useEffect(() => {
    if (!visible) setPop(null);
  }, [visible]);
  const nr = norm(root);
  const np = norm(path);
  const inRoot = np === nr || np.startsWith(nr + '/');
  const rootClean = root.replace(/[\\/]+$/, '');
  const segs = (inRoot ? path.slice(rootClean.length) : path).split(/[\\/]/).filter(Boolean);
  const rootLabel = inRoot ? baseName(root) || root : '';
  // When the path is too long, scroll to the far right so the file name stays visible
  useLayoutEffect(() => {
    if (box.current) box.current.scrollLeft = box.current.scrollWidth;
  }, [path]);

  const dirAt = (i: number) => (i < 0 ? root : join(root, segs.slice(0, i + 1).join(sepOf(root))));
  const openPop = (e: React.MouseEvent<HTMLElement>, dir: string) => {
    const r = e.currentTarget.getBoundingClientRect();
    const maxW = Math.min(400, Math.max(200, window.innerWidth - 16));
    setPop({ dir, x: Math.max(8, Math.min(r.left, window.innerWidth - maxW - 8)), y: r.bottom + 4 });
  };

  return (
    <div className="wp-crumbs" ref={box} title={path} aria-label={tx('filePath')}>
      {inRoot && (
        <button className="wp-crumb" onClick={(e) => openPop(e, root)}>
          {rootLabel}
        </button>
      )}
      {segs.map((s, i) => {
        const last = i === segs.length - 1;
        return (
          <span key={i} className="wp-crumb-item">
            {(i > 0 || inRoot) && (
              <span className="wp-crumb-sep">
                <Icon name="chevron" size={12} />
              </span>
            )}
            {last ? (
              <span className="wp-crumb cur">
                {s}
                {dirty && (
                  <span className="wp-dot" title={tx('unsavedChanges')}>
                    •
                  </span>
                )}
              </span>
            ) : (
              <button className="wp-crumb" onClick={(e) => (inRoot ? openPop(e, dirAt(i)) : undefined)}>
                {s}
              </button>
            )}
          </span>
        );
      })}
      {pop && (
        <DirPopover
          hostId={hostId}
          dir={pop.dir}
          hidden={hidden}
          git={git}
          selected={path}
          x={pop.x}
          y={pop.y}
          onClose={() => setPop(null)}
          onOpen={(p) => {
            setPop(null);
            onOpen(p);
          }}
        />
      )}
    </div>
  );
}

function DirPopover({
  hostId,
  dir,
  hidden,
  git,
  selected,
  x,
  y,
  onClose,
  onOpen,
}: {
  hostId: string;
  dir: string;
  hidden: boolean;
  git: GitInfo | null;
  selected: string;
  x: number;
  y: number;
  onClose: () => void;
  onOpen: (p: string) => void;
}) {
  const [kids, setKids] = useState<Record<string, DirEntry[]>>({});
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const box = useRef<HTMLDivElement>(null);
  const load = useCallback(
    (d: string) =>
      rpc<{ entries: DirEntry[] }>(hostId, 'fs.list', { path: d, showHidden: hidden })
        .then((r) => setKids((k) => ({ ...k, [d]: r.entries })))
        .catch(errorToast),
    [hostId, hidden],
  );
  useEffect(() => {
    load(dir);
  }, [dir, load]);
  useEffect(() => {
    const down = (e: MouseEvent) => !box.current?.contains(e.target as Node) && onClose();
    const key = (e: KeyboardEvent) => e.key === 'Escape' && onClose();
    window.addEventListener('mousedown', down);
    window.addEventListener('keydown', key);
    return () => {
      window.removeEventListener('mousedown', down);
      window.removeEventListener('keydown', key);
    };
  }, [onClose]);
  const rows = flatten(dir, 0, kids, expanded);
  return (
    <div
      className="wp-pop"
      ref={box}
      style={{ left: x, top: y, maxWidth: 'calc(100vw - 16px)' }}
      role="tree"
      aria-label={tx('folderContents')}
    >
      {!kids[dir] ? (
        <div className="wp-tip wp-tip-loading">
          <span className="spinner mini" />
          <span>{tx('loadingFiles')}</span>
        </div>
      ) : rows.length === 0 ? (
        <div className="wp-tip">{tx('thisFolderIsEmpty')}</div>
      ) : (
        <Rows
          rows={rows}
          scroller={box}
          git={git}
          selected={selected}
          onToggle={(r) => {
            const n = new Set(expanded);
            if (n.has(r.path)) n.delete(r.path);
            else {
              n.add(r.path);
              if (!kids[r.path]) load(r.path);
            }
            setExpanded(n);
          }}
          onOpen={(r) => onOpen(r.path)}
        />
      )}
    </div>
  );
}

/** The AI browser tab's icon: it pulses while the AI acts in that browser */
export function AiTabIcon({ hostId, sessionId }: { hostId: string; sessionId: string }) {
  const busy = useAiBrowserBusy(hostId, sessionId);
  return (
    <span className={`aiweb-tab-icon ${busy ? 'busy' : ''}`}>
      <Icon name="bot" size={13} />
    </span>
  );
}
