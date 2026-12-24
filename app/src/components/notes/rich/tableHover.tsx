import type { Editor as TiptapEditor } from '@tiptap/core';
import type { Dispatch, SetStateAction } from 'react';
import { writeClipboard } from '../../../clipboard';
import { getT } from '../../../i18n';
import { toast } from '../../../store';
import { Icon } from '../../Icon';
import { openMenu } from '../../Overlay';
import type { TableHoverState } from './types';

const t = getT('notes');

export type RunOnTableCell = (cellEl: HTMLTableCellElement | null, action: (ed: TiptapEditor) => void) => void;

export function measureTableHoverBox(
  root: HTMLDivElement | null,
  tableEl: HTMLTableElement,
  cellEl: HTMLTableCellElement | null,
): TableHoverState | null {
  if (!root || !tableEl.isConnected) return null;
  const rr = root.getBoundingClientRect();
  const tr = tableEl.getBoundingClientRect();
  const rows = Array.from(tableEl.rows);
  const rowCount = rows.length;
  const colCount = rows[0]?.cells.length ?? 0;
  const resolvedCell = cellEl && cellEl.isConnected ? cellEl : (rows[0]?.cells[0] ?? null);
  const rowEl = (resolvedCell?.parentElement as HTMLTableRowElement | null) ?? rows[0] ?? null;
  const rowIndex = rowEl ? rows.indexOf(rowEl) : 0;
  const colIndex = resolvedCell ? resolvedCell.cellIndex : 0;
  const rowRect = rowEl?.getBoundingClientRect();
  const cellRect = resolvedCell?.getBoundingClientRect();
  return {
    tableEl,
    tableTop: tr.top - rr.top,
    tableLeft: tr.left - rr.left,
    tableWidth: tr.width,
    tableHeight: tr.height,
    rowEl,
    rowIndex: Math.max(0, rowIndex),
    rowCount,
    rowTop: rowRect ? rowRect.top - rr.top : tr.top - rr.top,
    rowHeight: rowRect ? rowRect.height : 0,
    cellEl: resolvedCell,
    colIndex: Math.max(0, colIndex),
    colCount,
    colLeft: cellRect ? cellRect.left - rr.left : tr.left - rr.left,
    colWidth: cellRect ? cellRect.width : 0,
  };
}

export function openTableColMenuForCell(
  e: React.MouseEvent,
  cell: HTMLTableCellElement,
  colCount: number,
  runOnTableCell: RunOnTableCell,
  setTableHover: Dispatch<SetStateAction<TableHoverState | null>>,
  setTableHighlight: Dispatch<SetStateAction<'row' | 'col' | null>>,
) {
  openMenu(e, [
    {
      label: t('tableAddColLeft'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnBefore().run()),
    },
    {
      label: t('tableAddColRight'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnAfter().run()),
    },
    '-',
    {
      label: t('tableDelCol'),
      icon: 'trash',
      danger: true,
      disabled: colCount <= 1,
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteColumn().run()),
    },
    {
      label: t('tableDel'),
      icon: 'trash',
      danger: true,
      run: () => {
        runOnTableCell(cell, (ed) => ed.chain().focus().deleteTable().run());
        setTableHover(null);
        setTableHighlight(null);
      },
    },
  ]);
}

export function openTableRowMenuForCell(
  e: React.MouseEvent,
  cell: HTMLTableCellElement,
  rowCount: number,
  runOnTableCell: RunOnTableCell,
  setTableHover: Dispatch<SetStateAction<TableHoverState | null>>,
  setTableHighlight: Dispatch<SetStateAction<'row' | 'col' | null>>,
) {
  openMenu(e, [
    {
      label: t('tableAddRowAbove'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowBefore().run()),
    },
    {
      label: t('tableAddRowBelow'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowAfter().run()),
    },
    '-',
    {
      label: t('tableDelRow'),
      icon: 'trash',
      danger: true,
      disabled: rowCount <= 1,
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteRow().run()),
    },
    {
      label: t('tableDel'),
      icon: 'trash',
      danger: true,
      run: () => {
        runOnTableCell(cell, (ed) => ed.chain().focus().deleteTable().run());
        setTableHover(null);
        setTableHighlight(null);
      },
    },
  ]);
}

export function openTableCellContextMenu(
  e: React.MouseEvent,
  cell: HTMLTableCellElement,
  tableEl: HTMLTableElement,
  runOnTableCell: RunOnTableCell,
  setTableHover: Dispatch<SetStateAction<TableHoverState | null>>,
  setTableHighlight: Dispatch<SetStateAction<'row' | 'col' | null>>,
) {
  const rowCount = tableEl.rows.length;
  const colCount = tableEl.rows[0]?.cells.length ?? 0;
  const selText = window.getSelection()?.toString() ?? '';
  openMenu(e, [
    ...(selText
      ? [
          {
            label: t('copyCode'),
            icon: 'copy',
            run: () => void writeClipboard(selText).then(() => toast(t('copiedText'))),
          },
          '-' as const,
        ]
      : []),
    {
      label: t('tableAddRowAbove'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowBefore().run()),
    },
    {
      label: t('tableAddRowBelow'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowAfter().run()),
    },
    {
      label: t('tableAddColLeft'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnBefore().run()),
    },
    {
      label: t('tableAddColRight'),
      icon: 'plus',
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnAfter().run()),
    },
    '-',
    {
      label: t('tableDelRow'),
      icon: 'trash',
      danger: true,
      disabled: rowCount <= 1,
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteRow().run()),
    },
    {
      label: t('tableDelCol'),
      icon: 'trash',
      danger: true,
      disabled: colCount <= 1,
      run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteColumn().run()),
    },
    '-',
    {
      label: t('tableDel'),
      icon: 'trash',
      danger: true,
      run: () => {
        runOnTableCell(cell, (ed) => ed.chain().focus().deleteTable().run());
        setTableHover(null);
        setTableHighlight(null);
      },
    },
  ]);
}

export interface TableHoverOverlaysProps {
  tableHover: TableHoverState;
  tableHighlight: 'row' | 'col' | null;
  setTableHighlight: Dispatch<SetStateAction<'row' | 'col' | null>>;
  cancelTableLeave: () => void;
  handleTableCtrlMouseLeave: (e: React.MouseEvent) => void;
  openTableColMenu: (e: React.MouseEvent, cell: HTMLTableCellElement, colCount: number) => void;
  openTableRowMenu: (e: React.MouseEvent, cell: HTMLTableCellElement, rowCount: number) => void;
  runOnTableCell: RunOnTableCell;
}

export function TableHoverOverlays({
  tableHover,
  tableHighlight,
  setTableHighlight,
  cancelTableLeave,
  handleTableCtrlMouseLeave,
  openTableColMenu,
  openTableRowMenu,
  runOnTableCell,
}: TableHoverOverlaysProps) {
  return (
    <>
      {tableHighlight === 'col' && tableHover.cellEl && (
        <div
          className="nw-tbl-hl"
          style={{
            top: tableHover.tableTop,
            left: tableHover.colLeft,
            width: tableHover.colWidth,
            height: tableHover.tableHeight,
          }}
          aria-hidden="true"
        />
      )}
      {tableHighlight === 'row' && tableHover.rowEl && (
        <div
          className="nw-tbl-hl"
          style={{
            top: tableHover.rowTop,
            left: tableHover.tableLeft,
            width: tableHover.tableWidth,
            height: tableHover.rowHeight,
          }}
          aria-hidden="true"
        />
      )}

      {/* Top Column Pill Handle (`⋯`) */}
      {tableHover.cellEl && (
        <button
          type="button"
          className="nw-tbl-ctrl nw-tbl-col-handle"
          style={{
            top: tableHover.tableTop - 6,
            left: tableHover.colLeft + tableHover.colWidth / 2,
          }}
          contentEditable={false}
          title={t('tableColActions')}
          aria-label={t('tableColActions')}
          onMouseEnter={() => {
            cancelTableLeave();
            setTableHighlight('col');
          }}
          onMouseLeave={(e) => {
            setTableHighlight(null);
            handleTableCtrlMouseLeave(e);
          }}
          onMouseDown={(e) => e.preventDefault()}
          onClick={(e) => {
            if (tableHover.cellEl) openTableColMenu(e, tableHover.cellEl, tableHover.colCount);
          }}
        >
          <span className="nw-tbl-dots-h" aria-hidden="true" />
        </button>
      )}

      {/* Left Row Pill Handle (`⋮`) */}
      {tableHover.cellEl && tableHover.rowEl && (
        <button
          type="button"
          className="nw-tbl-ctrl nw-tbl-row-handle"
          style={{
            top: tableHover.rowTop + tableHover.rowHeight / 2,
            left: tableHover.tableLeft - 6,
          }}
          contentEditable={false}
          title={t('tableRowActions')}
          aria-label={t('tableRowActions')}
          onMouseEnter={() => {
            cancelTableLeave();
            setTableHighlight('row');
          }}
          onMouseLeave={(e) => {
            setTableHighlight(null);
            handleTableCtrlMouseLeave(e);
          }}
          onMouseDown={(e) => e.preventDefault()}
          onClick={(e) => {
            if (tableHover.cellEl) openTableRowMenu(e, tableHover.cellEl, tableHover.rowCount);
          }}
        >
          <span className="nw-tbl-dots-v" aria-hidden="true" />
        </button>
      )}

      {/* Right Edge `+` Add Column Strip */}
      <button
        type="button"
        className="nw-tbl-ctrl nw-tbl-add-col"
        style={{
          top: tableHover.tableTop,
          left: tableHover.tableLeft + tableHover.tableWidth + 4,
          height: tableHover.tableHeight,
        }}
        contentEditable={false}
        title={t('tableAddCol')}
        aria-label={t('tableAddCol')}
        onMouseEnter={cancelTableLeave}
        onMouseLeave={handleTableCtrlMouseLeave}
        onMouseDown={(e) => e.preventDefault()}
        onClick={() => {
          const targetRow =
            (tableHover.rowEl?.isConnected ? tableHover.rowEl : null) ?? tableHover.tableEl.rows[0];
          const lastCell = targetRow?.cells[targetRow.cells.length - 1] ?? null;
          runOnTableCell(lastCell, (ed) => ed.chain().focus().addColumnAfter().run());
        }}
      >
        <Icon name="plus" size={11} />
      </button>

      {/* Bottom Edge `+` Add Row Strip */}
      <button
        type="button"
        className="nw-tbl-ctrl nw-tbl-add-row"
        style={{
          top: tableHover.tableTop + tableHover.tableHeight + 4,
          left: tableHover.tableLeft,
          width: tableHover.tableWidth,
        }}
        contentEditable={false}
        title={t('tableAddRow')}
        aria-label={t('tableAddRow')}
        onMouseEnter={cancelTableLeave}
        onMouseLeave={handleTableCtrlMouseLeave}
        onMouseDown={(e) => e.preventDefault()}
        onClick={() => {
          const rows = tableHover.tableEl.rows;
          const lastCell = rows[rows.length - 1]?.cells[0] ?? null;
          runOnTableCell(lastCell, (ed) => ed.chain().focus().addRowAfter().run());
        }}
      >
        <Icon name="plus" size={11} />
      </button>
    </>
  );
}
