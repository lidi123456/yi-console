import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { getT } from '../../i18n';
import type { FileIssueBadge } from '../../reviewState';
import { FileIcon, gitMark, gitText, LineStat } from '../fileIcons';
import { Icon } from '../Icon';
import { isGitIgnored, norm, OVERSCAN, parentOf, VIRTUAL_MIN, type GitInfo, type TreeRow } from './utils';

const tx = getT('filePanel');

export function Rows({
  rows,
  scroller,
  selected,
  focused,
  git,
  loadingDirs,
  onToggle,
  onOpen,
  onMenu,
  onDragRow,
  dropDir,
  onDropOver,
  stats,
  onDiscard,
  reviewBadges,
  reviewRelOf,
  reviewCleanCheck,
}: {
  rows: TreeRow[];
  /** The scrolling element the rows sit in; given, long lists are virtualized (rows all share one height) */
  scroller?: React.RefObject<HTMLElement | null>;
  /** Changes view: show lines added/removed to the right of file rows */
  stats?: boolean;
  onDiscard?: (r: TreeRow) => void;
  selected?: string;
  /** Keyboard cursor (row key), separate from the opened file as in VS Code */
  focused?: string | null;
  git?: GitInfo | null;
  /** Directories currently fetching children */
  loadingDirs?: Set<string>;
  /** Start dragging a row (dropping into the input box inserts a reference) */
  onDragRow?: (e: React.DragEvent, r: TreeRow) => void;
  /** Directory currently being uploaded to (highlighted) */
  dropDir?: string | null;
  /** System files dragged over a row: a directory row means that directory, a file row means its parent directory */
  onDropOver?: (dir: string) => void;
  onToggle: (r: TreeRow) => void;
  onOpen: (r: TreeRow) => void;
  onMenu?: (e: React.MouseEvent, r: TreeRow) => void;
  reviewBadges?: Map<string, FileIssueBadge>;
  reviewRelOf?: (absPath: string) => string;
  reviewCleanCheck?: (relPath: string) => boolean;
}) {
  const box = useRef<HTMLDivElement>(null);
  const virtual = !!scroller && rows.length > VIRTUAL_MIN;
  // Row height comes from CSS (taller on phones), measured from a rendered row
  const [rowH, setRowH] = useState(26);
  const rowHRef = useRef(rowH);
  rowHRef.current = rowH;
  const [win, setWin] = useState<[number, number]>([0, 2 * OVERSCAN]);
  /** Where the rows start inside the scroller (notices and totals may sit above them) */
  const offsetIn = (el: HTMLElement) => box.current!.getBoundingClientRect().top - el.getBoundingClientRect().top + el.scrollTop;
  useLayoutEffect(() => {
    const el = scroller?.current;
    if (!virtual || !el || !box.current) return;
    let raf = 0;
    const syncRowHeight = () => {
      if (!box.current) return false;
      const sample = box.current.querySelector<HTMLElement>('.wp-row');
      const h = sample?.offsetHeight || rowHRef.current;
      if (h !== rowHRef.current) {
        setRowH(h);
        return true;
      }
      return false;
    };
    const update = () => {
      if (!box.current) return;
      if (syncRowHeight()) return;
      const h = rowHRef.current;
      const y = el.scrollTop - offsetIn(el);
      const from = Math.max(0, Math.floor(y / h) - OVERSCAN);
      const to = Math.min(rows.length, Math.ceil((y + el.clientHeight) / h) + OVERSCAN);
      setWin((w) => (w[0] === from && w[1] === to ? w : [from, to]));
    };
    const onScroll = () => {
      if (raf) return;
      raf = requestAnimationFrame(() => {
        raf = 0;
        update();
      });
    };
    update();
    el.addEventListener('scroll', onScroll, { passive: true });
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => {
      if (raf) cancelAnimationFrame(raf);
      el.removeEventListener('scroll', onScroll);
      ro.disconnect();
    };
  }, [virtual, rows.length, rowH, scroller]); // eslint-disable-line react-hooks/exhaustive-deps
  // The keyboard cursor may move to a row that isn't rendered: scroll it into view by position
  useEffect(() => {
    const el = scroller?.current;
    if (!virtual || !el || !box.current || focused == null) return;
    const i = rows.findIndex((r) => r.key === focused);
    if (i < 0) return;
    const top = offsetIn(el) + i * rowH;
    if (top < el.scrollTop) el.scrollTop = top;
    else if (top + rowH > el.scrollTop + el.clientHeight) el.scrollTop = top + rowH - el.clientHeight;
  }, [focused]); // eslint-disable-line react-hooks/exhaustive-deps
  const from = virtual ? Math.min(win[0], rows.length) : 0;
  const to = virtual ? Math.min(Math.max(win[1], from), rows.length) : rows.length;
  return (
    <div ref={box} style={virtual ? { paddingTop: from * rowH, paddingBottom: (rows.length - to) * rowH } : undefined}>
      {rows.slice(from, to).map((r) => {
        const g = git && !r.isDir ? git.files.get(norm(r.path)) : undefined;
        const mark = g ? gitMark(g.status) : null;
        const dirChanged = !!git && r.isDir && !r.expanded && git.dirs.has(norm(r.path));
        const ignored = !r.loading && !mark && !dirChanged && isGitIgnored(git, r.path);
        const revRel = !r.isDir && reviewRelOf ? reviewRelOf(r.path) : '';
        const revBadge = revRel && reviewBadges ? reviewBadges.get(revRel) : undefined;
        const revTopSev = revBadge ? (revBadge.high > 0 ? 'high' : revBadge.medium > 0 ? 'medium' : 'low') : null;
        const revClean = !!revRel && !revBadge && !!reviewCleanCheck?.(revRel);
        return (
          <div
            key={r.key}
            role="treeitem"
            aria-expanded={r.isDir ? !!r.expanded : undefined}
            aria-selected={selected === r.path}
            data-path={r.path}
            data-key={r.key}
            data-dir={r.isDir ? '1' : undefined}
            className={`wp-row ${selected === r.path ? 'sel' : ''} ${focused === r.key ? 'kfocus' : ''} ${mark ? mark[1] : ignored ? 'g-ign' : ''} ${dirChanged ? 'g-dir' : ''} ${
              dropDir && r.isDir && r.path === dropDir ? 'drop' : ''
            }`}
            draggable={!r.loading && !!onDragRow}
            onDragStart={onDragRow ? (e) => onDragRow(e, r) : undefined}
            onDragOver={
              onDropOver
                ? (e) => {
                    if (!e.dataTransfer.types.includes('Files')) return;
                    e.preventDefault();
                    e.stopPropagation();
                    onDropOver(r.isDir ? r.path : parentOf(r.path));
                  }
                : undefined
            }
            style={{ paddingLeft: 8 + r.depth * 14 }}
            title={mark ? `${r.path}\n${gitText(mark[0])}` : ignored ? `${r.path}\n${tx('ignored')}` : r.path}
            onClick={() => (r.isDir ? onToggle(r) : onOpen(r))}
            onContextMenu={onMenu ? (e) => (e.stopPropagation(), onMenu(e, r)) : undefined}
          >
            {/* Same as VS Code's default icon theme: file icons sit in the chevron column, so directory and file names at the same level line up on the left */}
            <span className="wp-twist">
              {r.loading || (r.isDir && loadingDirs?.has(r.path)) ? (
                <span className="spinner mini" />
              ) : r.isDir ? (
                <span className={`chev ${r.expanded ? 'open' : ''}`}>
                  <Icon name="chevron" size={13} />
                </span>
              ) : (
                <FileIcon name={r.name} />
              )}
            </span>
            <span className="truncate wp-name">{r.name}</span>
            {/* Touch screens only (see .wp-row-more); before the counts and letter so those stay right-aligned */}
            {onMenu && !r.loading && (
              <button
                className="wp-row-more"
                title={tx('moreActions')}
                onClick={(e) => {
                  e.stopPropagation();
                  const rect = e.currentTarget.getBoundingClientRect();
                  onMenu({ clientX: rect.right - 180, clientY: rect.bottom + 2, preventDefault: () => {} } as unknown as React.MouseEvent, r);
                }}
              >
                <Icon name="more" size={13} />
              </button>
            )}
            {onDiscard && !r.loading && (
              <button
                type="button"
                className="wp-row-act danger"
                title={r.isDir ? tx('discardFolderChanges') : tx('discardFileChanges')}
                aria-label={r.isDir ? tx('discardFolderChanges') : tx('discardFileChanges')}
                onClick={(e) => {
                  e.stopPropagation();
                  onDiscard(r);
                }}
              >
                <Icon name="rotate-l" size={13} />
              </button>
            )}
            {revBadge && revBadge.total > 0 && revTopSev ? (
              <span
                className={`wp-row-rev-badge sev-${revTopSev} ${revBadge.open === 0 ? 'done' : ''}`}
                title={tx('reviewFoundCount', { n: revBadge.total })}
              >
                {revBadge.total}
              </span>
            ) : revClean ? (
              <span className="wp-row-rev-clean" title={tx('reviewFileCleanTip')}>
                <Icon name="check" size={11} />
              </span>
            ) : null}
            {stats && g && <LineStat a={g.added} d={g.deleted} />}
            {mark && <span className="wp-git">{mark[0]}</span>}
            {dirChanged && <span className="wp-git-dot" />}
          </div>
        );
      })}
    </div>
  );
}
