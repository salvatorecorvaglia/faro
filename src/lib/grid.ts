import type { FilterOp, ResultSet, Value } from '@/ipc/types';
import { formatValue } from './value';

// Reuse locale setup across the O(n log n) comparisons of a result-page sort.
const textCollator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });

export interface SortState {
  column: string;
  desc: boolean;
  columnIndex?: number;
}

export interface GridFilter {
  column: string;
  op: FilterOp;
  columnIndex?: number;
  value: string;
}

/**
 * Order two values.
 *
 * Comparison is by type, not by rendered text: `10` must sort after `9`, which
 * string comparison gets wrong. NULL always sorts last regardless of direction,
 * the convention in most SQL clients — burying the rows you can see under the
 * ones you cannot is rarely what anyone wants.
 */
export function compareValues(a: Value | undefined, b: Value | undefined): number {
  const aNull = !a || a.kind === 'null';
  const bNull = !b || b.kind === 'null';
  if (aNull && bNull) return 0;
  if (aNull) return 1;
  if (bNull) return -1;

  if ((a?.kind === 'int' || a?.kind === 'float') && (b?.kind === 'int' || b?.kind === 'float')) {
    return a.value < b.value ? -1 : a.value > b.value ? 1 : 0;
  }
  const an = numericText(a!);
  const bn = numericText(b!);
  if (an !== null && bn !== null) {
    const order = compareNumericText(an, bn);
    if (order !== null) return order;
  }

  if (a!.kind === 'bool' && b!.kind === 'bool') {
    return Number(a!.value) - Number(b!.value);
  }

  // localeCompare so accented text sorts next to its base letter rather than
  // after every ASCII character.
  return textCollator.compare(formatValue(a!), formatValue(b!));
}

function numericText(value: Value): string | null {
  switch (value.kind) {
    case 'int':
    case 'float':
      return Number.isFinite(value.value) ? String(value.value) : null;
    case 'decimal':
      return value.value;
    default:
      return null;
  }
}

function decimalParts(text: string) {
  const match = /^([+-]?)([0-9]*)(?:\.([0-9]*))?(?:e([+-]?[0-9]+))?$/i.exec(text.trim());
  if (!match) return null;
  const whole = match[2] ?? '';
  const fraction = match[3] ?? '';
  if (!whole && !fraction) return null;
  const allDigits = whole + fraction;
  const digits = allDigits.replace(/^0+/, '');
  if (!digits) return { sign: 0, magnitude: 0n, digits: '' };
  return {
    sign: match[1] === '-' ? -1 : 1,
    magnitude: BigInt(match[4] ?? '0') + BigInt(whole.length - (allDigits.length - digits.length)),
    digits: digits.replace(/0+$/, ''),
  };
}

function compareNumericText(a: string, b: string): number | null {
  const left = decimalParts(a);
  const right = decimalParts(b);
  if (!left || !right) return null;
  if (left.sign !== right.sign) return left.sign - right.sign;
  if (left.magnitude !== right.magnitude) {
    return left.sign * (left.magnitude < right.magnitude ? -1 : 1);
  }
  return left.sign * (left.digits < right.digits ? -1 : left.digits > right.digits ? 1 : 0);
}

/** Whether one cell satisfies one filter. */
export function matchesFilter(cell: Value | undefined, op: FilterOp, needle: string): boolean {
  const isNull = !cell || cell.kind === 'null';
  if (op === 'isNull') return isNull;
  if (op === 'isNotNull') return !isNull;
  if (isNull) return false;

  const text = formatValue(cell!);
  const lower = text.toLowerCase();
  const target = needle.toLowerCase();

  switch (op) {
    case 'equals':
      return lower === target;
    case 'notEquals':
      return lower !== target;
    case 'contains':
      return lower.includes(target);
    case 'startsWith':
      return lower.startsWith(target);
    case 'greaterThan':
    case 'lessThan': {
      const a = numericText(cell!);
      const cmp =
        (a === null ? null : compareNumericText(a, needle)) ??
        lower.localeCompare(target, undefined, { numeric: true });
      return op === 'greaterThan' ? cmp > 0 : cmp < 0;
    }
    default:
      return true;
  }
}

/**
 * Apply filters then sorting to a result set, in the client.
 *
 * Used for ad-hoc query results, where the rows are already in hand. Table
 * browsing pushes the same operations down into SQL instead, because sorting
 * the fetched page of a ten-million-row table would show the wrong rows.
 *
 * Returns the input unchanged when there is nothing to do, so the grid's
 * memoization can skip re-rendering.
 */
export function applyGridOps(
  result: ResultSet,
  sort: SortState | null,
  filters: GridFilter[],
): ResultSet {
  const active = filters.filter((f) => f.value !== '' || f.op === 'isNull' || f.op === 'isNotNull');
  if (!sort && active.length === 0) return result;

  const indexOf = new Map(result.columns.map((c, i) => [c.name, i]));

  let rows = result.rows;

  if (active.length > 0) {
    rows = rows.filter((row) =>
      active.every((f) => {
        const i = f.columnIndex ?? indexOf.get(f.column);
        // A filter on a column that is no longer present is ignored rather
        // than filtering everything away.
        return i === undefined || matchesFilter(row[i], f.op, f.value);
      }),
    );
  }

  if (sort) {
    const i = sort.columnIndex ?? indexOf.get(sort.column);
    if (i !== undefined) {
      // Copy before sorting: the unsorted rows belong to the tab's state and
      // sorting in place would mutate it.
      rows = [...rows].sort((ra, rb) => {
        const a = ra[i];
        const b = rb[i];
        // NULLs are ranked outside the direction flip. Negating the whole
        // comparison would drag them to the top on a descending sort, burying
        // the rows the user can actually read.
        const aNull = !a || a.kind === 'null';
        const bNull = !b || b.kind === 'null';
        if (aNull || bNull) return aNull && bNull ? 0 : aNull ? 1 : -1;

        const c = compareValues(a, b);
        return sort.desc ? -c : c;
      });
    }
  }

  return { ...result, rows };
}

/** Cycle a column through ascending → descending → unsorted. */
export function nextSort(
  current: SortState | null,
  column: string,
  columnIndex?: number,
): SortState | null {
  const identity = columnIndex === undefined ? { column } : { column, columnIndex };
  if (current?.column !== column || current.columnIndex !== columnIndex) {
    return { ...identity, desc: false };
  }
  if (!current.desc) return { ...identity, desc: true };
  return null;
}
