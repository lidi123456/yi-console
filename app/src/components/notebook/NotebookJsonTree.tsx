// Collapsible, high-performance JSON tree renderer for `application/json` notebook outputs
// with bounded expansion, chunked pagination for huge collections, and 1-click JSON/path copy.

import { useMemo, useState, type ReactNode } from 'react';
import { writeClipboard } from '../../clipboard';
import { getT, useLang } from '../../i18n';
import { toast } from '../../store';
import { Icon } from '../Icon';

const t = getT('notebook');

const INITIAL_PAGE_SIZE = 50;
const PAGE_STEP = 100;
const MAX_STRING_PREVIEW = 240;

function formatJsonPath(parent: string, key: string | number): string {
  if (typeof key === 'number') return `${parent}[${key}]`;
  if (/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key)) return `${parent}.${key}`;
  return `${parent}[${JSON.stringify(key)}]`;
}

function safeStringify(value: unknown, indent = 2): string {
  try {
    return JSON.stringify(value, null, indent) ?? String(value);
  } catch {
    return String(value);
  }
}

interface JsonNodeProps {
  name?: string | number;
  value: unknown;
  path: string;
  depth: number;
  expandGen: number;
  defaultOpenDepth: number;
  onCopyText: (text: string, label: string) => void;
}

function JsonNode({ name, value, path, depth, expandGen, defaultOpenDepth, onCopyText }: JsonNodeProps) {
  useLang();
  const isArr = Array.isArray(value);
  const isObj = !isArr && value !== null && typeof value === 'object';
  const isContainer = isArr || isObj;

  const [openState, setOpenState] = useState<{ gen: number; open: boolean }>(() => ({
    gen: expandGen,
    open: depth < defaultOpenDepth,
  }));
  const [limit, setLimit] = useState(INITIAL_PAGE_SIZE);
  const [strExpanded, setStrExpanded] = useState(false);

  const open = openState.gen === expandGen ? openState.open : depth < defaultOpenDepth;
  const toggleOpen = () => setOpenState({ gen: expandGen, open: !open });

  const entries = useMemo<Array<[string | number, unknown]>>(() => {
    if (!isContainer) return [];
    if (isArr) return (value as unknown[]).map((v, i) => [i, v]);
    return Object.entries(value as Record<string, unknown>);
  }, [isContainer, isArr, value]);

  const keyLabel =
    name !== undefined ? (
      <span className="nb-json-key">
        {typeof name === 'number' ? name : JSON.stringify(name)}
        <span className="nb-json-colon">: </span>
      </span>
    ) : null;

  const renderActions = () => (
    <span className="nb-json-node-actions">
      <button
        type="button"
        className="nb-json-act"
        title={t('copyJsonPath')}
        aria-label={t('copyJsonPath')}
        onClick={(e) => {
          e.stopPropagation();
          onCopyText(path, t('copiedPath'));
        }}
      >
        <Icon name="link" size={11} />
      </button>
      <button
        type="button"
        className="nb-json-act"
        title={t('copyValue')}
        aria-label={t('copyValue')}
        onClick={(e) => {
          e.stopPropagation();
          onCopyText(typeof value === 'string' ? value : safeStringify(value, 2), t('copied'));
        }}
      >
        <Icon name="copy" size={11} />
      </button>
    </span>
  );

  if (!isContainer) {
    let valNode: ReactNode;
    if (value === null) {
      valNode = <span className="nb-json-null">{t('jsonNull')}</span>;
    } else if (typeof value === 'boolean') {
      valNode = <span className="nb-json-bool">{value ? 'true' : 'false'}</span>;
    } else if (typeof value === 'number') {
      valNode = <span className="nb-json-num">{String(value)}</span>;
    } else if (typeof value === 'string') {
      const long = value.length > MAX_STRING_PREVIEW && !strExpanded;
      const shown = long ? `${value.slice(0, MAX_STRING_PREVIEW)}…` : value;
      valNode = (
        <>
          <span className="nb-json-str">{JSON.stringify(shown)}</span>
          {value.length > MAX_STRING_PREVIEW && (
            <button
              type="button"
              className="nb-inline-link"
              onClick={() => setStrExpanded((v) => !v)}
            >
              {strExpanded ? t('collapseText') : t('expandChars', { count: value.length })}
            </button>
          )}
        </>
      );
    } else {
      valNode = <span className="nb-json-null">{String(value)}</span>;
    }

    return (
      <div className="nb-json-row nb-json-leaf">
        <span className="nb-json-spacer" />
        {keyLabel}
        {valNode}
        {renderActions()}
      </div>
    );
  }

  const openBrace = isArr ? '[' : '{';
  const closeBrace = isArr ? ']' : '}';
  const count = entries.length;
  const empty = count === 0;
  const visibleEntries = open ? entries.slice(0, limit) : [];
  const remaining = count - visibleEntries.length;

  return (
    <div className="nb-json-branch">
      <div
        className={`nb-json-row nb-json-toggle ${empty ? 'is-empty' : ''}`}
        onClick={empty ? undefined : toggleOpen}
      >
        <span className={`nb-json-caret ${open ? 'is-open' : ''}`} aria-hidden="true">
          {!empty && <Icon name="chevron" size={11} />}
        </span>
        {keyLabel}
        <span className="nb-json-punct">{openBrace}</span>
        {empty ? (
          <span className="nb-json-punct">{closeBrace}</span>
        ) : !open ? (
          <>
            <span className="nb-json-summary">
              {isArr ? t('jsonItems', { count }) : t('jsonKeys', { count })}
            </span>
            <span className="nb-json-punct">{closeBrace}</span>
          </>
        ) : null}
        {renderActions()}
      </div>
      {open && !empty && (
        <div className="nb-json-children">
          {visibleEntries.map(([k, v]) => (
            <JsonNode
              key={String(k)}
              name={k}
              value={v}
              path={formatJsonPath(path, k)}
              depth={depth + 1}
              expandGen={expandGen}
              defaultOpenDepth={defaultOpenDepth}
              onCopyText={onCopyText}
            />
          ))}
          {remaining > 0 && (
            <div className="nb-json-more">
              <button
                type="button"
                className="nb-inline-link"
                onClick={() => setLimit((n) => n + PAGE_STEP)}
              >
                {t('showMoreItems', { count: Math.min(remaining, PAGE_STEP), remaining })}
              </button>
            </div>
          )}
          <div className="nb-json-row nb-json-close">
            <span className="nb-json-spacer" />
            <span className="nb-json-punct">{closeBrace}</span>
          </div>
        </div>
      )}
    </div>
  );
}

export function NotebookJsonTree({ data, rootLabel }: { data: unknown; rootLabel?: string }) {
  useLang();
  const [expandState, setExpandState] = useState<{ gen: number; depth: number }>({ gen: 0, depth: 2 });
  const [copied, setCopied] = useState(false);

  const copyText = async (text: string, msg: string) => {
    const ok = await writeClipboard(text);
    if (ok) {
      toast(msg);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  const copyAll = async () => {
    const ok = await writeClipboard(safeStringify(data, 2));
    if (ok) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  return (
    <div className="nb-json-tree">
      <div className="nb-json-bar">
        <span className="nb-json-badge">{rootLabel ?? 'JSON'}</span>
        <div className="nb-json-bar-actions">
          <button
            type="button"
            className="nb-mini-btn"
            title={t('expandAll')}
            onClick={() => setExpandState((s) => ({ gen: s.gen + 1, depth: 8 }))}
          >
            {t('expandAll')}
          </button>
          <button
            type="button"
            className="nb-mini-btn"
            title={t('collapseAll')}
            onClick={() => setExpandState((s) => ({ gen: s.gen + 1, depth: 1 }))}
          >
            {t('collapseAll')}
          </button>
          <button
            type="button"
            className="nb-mini-btn"
            title={copied ? t('copied') : t('copyJson')}
            onClick={() => void copyAll()}
          >
            <Icon name={copied ? 'check' : 'copy'} size={12} />
            <span>{copied ? t('copied') : t('copyJson')}</span>
          </button>
        </div>
      </div>
      <div className="nb-json-body mono">
        <JsonNode
          value={data}
          path="$"
          depth={0}
          expandGen={expandState.gen}
          defaultOpenDepth={expandState.depth}
          onCopyText={(text, label) => void copyText(text, label)}
        />
      </div>
    </div>
  );
}
