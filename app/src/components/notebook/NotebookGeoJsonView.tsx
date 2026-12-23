// Zero-network SVG bounding-box projection viewer for `application/geo+json` notebook outputs.
// Supports Point, MultiPoint, LineString, MultiLineString, Polygon (with holes), MultiPolygon,
// GeometryCollection, Feature, and FeatureCollection, plus interactive property inspection & JSON view toggle.

import { useMemo, useState } from 'react';
import { getT, useLang } from '../../i18n';
import { Icon } from '../Icon';
import { NotebookJsonTree } from './NotebookJsonTree';

const t = getT('notebook');

type Position = [number, number];

interface FlatFeature {
  index: number;
  properties: Record<string, unknown> | null;
  points: Position[];
  lines: Position[][];
  /** Each polygon is an array of rings (outer ring first, followed by optional hole rings). */
  polygons: Position[][][];
}

function isPos(v: unknown): v is Position {
  return (
    Array.isArray(v) &&
    v.length >= 2 &&
    typeof v[0] === 'number' &&
    typeof v[1] === 'number' &&
    Number.isFinite(v[0]) &&
    Number.isFinite(v[1])
  );
}

function readPosList(v: unknown): Position[] {
  if (!Array.isArray(v)) return [];
  const out: Position[] = [];
  for (const item of v) {
    if (isPos(item)) out.push([item[0], item[1]]);
  }
  return out;
}

const MAX_GEO_RECURSION_DEPTH = 32;

function collectGeometry(geom: unknown, target: FlatFeature, depth = 0): void {
  if (depth > MAX_GEO_RECURSION_DEPTH || !geom || typeof geom !== 'object') return;
  const g = geom as { type?: unknown; coordinates?: unknown; geometries?: unknown };
  const gType = typeof g.type === 'string' ? g.type : '';
  switch (gType) {
    case 'Point':
      if (isPos(g.coordinates)) target.points.push([g.coordinates[0], g.coordinates[1]]);
      break;
    case 'MultiPoint':
      target.points.push(...readPosList(g.coordinates));
      break;
    case 'LineString': {
      const pts = readPosList(g.coordinates);
      if (pts.length >= 2) target.lines.push(pts);
      else if (pts.length === 1) target.points.push(pts[0]);
      break;
    }
    case 'MultiLineString':
      if (Array.isArray(g.coordinates)) {
        for (const seg of g.coordinates) {
          const pts = readPosList(seg);
          if (pts.length >= 2) target.lines.push(pts);
        }
      }
      break;
    case 'Polygon':
      if (Array.isArray(g.coordinates)) {
        const rings = g.coordinates.map(readPosList).filter((r) => r.length >= 3);
        if (rings.length > 0) target.polygons.push(rings);
      }
      break;
    case 'MultiPolygon':
      if (Array.isArray(g.coordinates)) {
        for (const poly of g.coordinates) {
          if (!Array.isArray(poly)) continue;
          const rings = poly.map(readPosList).filter((r) => r.length >= 3);
          if (rings.length > 0) target.polygons.push(rings);
        }
      }
      break;
    case 'GeometryCollection':
      if (Array.isArray(g.geometries)) {
        for (const child of g.geometries) collectGeometry(child, target, depth + 1);
      }
      break;
    default:
      break;
  }
}

function extractGeoFeatures(data: unknown): FlatFeature[] {
  if (!data || typeof data !== 'object') return [];
  const obj = data as { type?: unknown; features?: unknown; geometry?: unknown; properties?: unknown };
  const out: FlatFeature[] = [];
  if (obj.type === 'FeatureCollection' && Array.isArray(obj.features)) {
    for (let i = 0; i < obj.features.length; i++) {
      const f = obj.features[i] as { geometry?: unknown; properties?: unknown } | null;
      if (!f || typeof f !== 'object') continue;
      const flat: FlatFeature = {
        index: out.length,
        properties: f.properties && typeof f.properties === 'object' && !Array.isArray(f.properties)
          ? (f.properties as Record<string, unknown>)
          : null,
        points: [],
        lines: [],
        polygons: [],
      };
      collectGeometry(f.geometry, flat);
      if (flat.points.length || flat.lines.length || flat.polygons.length) out.push(flat);
    }
    return out;
  }
  if (obj.type === 'Feature') {
    const flat: FlatFeature = {
      index: 0,
      properties: obj.properties && typeof obj.properties === 'object' && !Array.isArray(obj.properties)
        ? (obj.properties as Record<string, unknown>)
        : null,
      points: [],
      lines: [],
      polygons: [],
    };
    collectGeometry(obj.geometry, flat);
    if (flat.points.length || flat.lines.length || flat.polygons.length) out.push(flat);
    return out;
  }
  const flat: FlatFeature = { index: 0, properties: null, points: [], lines: [], polygons: [] };
  collectGeometry(obj, flat);
  if (flat.points.length || flat.lines.length || flat.polygons.length) out.push(flat);
  return out;
}

const FEATURE_PALETTE = ['#2563eb', '#0d9488', '#d97706', '#7c3aed', '#e11d48', '#16a34a', '#0284c7', '#c026d3'];

export function NotebookGeoJsonView({ data }: { data: unknown }) {
  useLang();
  const [mode, setMode] = useState<'map' | 'json'>('map');
  const [selectedIdx, setSelectedIdx] = useState<number | null>(null);

  const projected = useMemo(() => {
    const features = extractGeoFeatures(data);
    let minLon = Infinity;
    let maxLon = -Infinity;
    let minLat = Infinity;
    let maxLat = -Infinity;

    const visit = (p: Position) => {
      if (p[0] < minLon) minLon = p[0];
      if (p[0] > maxLon) maxLon = p[0];
      if (p[1] < minLat) minLat = p[1];
      if (p[1] > maxLat) maxLat = p[1];
    };
    for (const f of features) {
      for (const p of f.points) visit(p);
      for (const line of f.lines) for (const p of line) visit(p);
      for (const poly of f.polygons) for (const ring of poly) for (const p of ring) visit(p);
    }

    if (!Number.isFinite(minLon) || !Number.isFinite(maxLon) || !Number.isFinite(minLat) || !Number.isFinite(maxLat)) {
      return { features, valid: false as const };
    }

    // Preserve exact unpadded bounds for display before any degenerate-axis handling
    const rawBbox = [minLon, minLat, maxLon, maxLat] as const;

    // Use half-sums so extreme finite coordinates (e.g. +/-1e308) do not overflow midpoints
    const midLon = minLon / 2 + maxLon / 2;
    const midLat = minLat / 2 + maxLat / 2;
    const isLatLon = minLat >= -90 && maxLat <= 90 && minLon >= -180 && maxLon <= 180;
    const cosLat = isLatLon ? Math.max(0.2, Math.cos((midLat * Math.PI) / 180)) : 1;

    const rawSpanX = (maxLon - minLon) * cosLat;
    const rawSpanY = maxLat - minLat;
    if (!Number.isFinite(rawSpanX) || !Number.isFinite(rawSpanY)) {
      return { features, valid: false as const };
    }

    let spanX = rawSpanX;
    let spanY = rawSpanY;
    if (spanX < 1e-9 && spanY < 1e-9) {
      spanX = cosLat;
      spanY = 1;
    } else if (spanX < 1e-9) {
      spanX = spanY;
    } else if (spanY < 1e-9) {
      spanY = spanX;
    }

    const W = 640;
    const H = 340;
    const pad = 28;
    const availW = W - pad * 2;
    const availH = H - pad * 2;
    const scale = Math.min(availW / spanX, availH / spanY);
    if (!Number.isFinite(scale) || scale <= 0) {
      return { features, valid: false as const };
    }

    // Project symmetrically around (midLon, midLat) so points and horizontal/vertical lines stay centered
    const cx = W / 2;
    const cy = H / 2;
    const project = (p: Position): [number, number] => [
      cx + (p[0] - midLon) * cosLat * scale,
      cy + (midLat - p[1]) * scale,
    ];

    const shapes = features.map((f) => {
      const polygonPaths = f.polygons.map((rings) =>
        rings
          .map((ring) => {
            const coords = ring.map(project);
            return `${coords.map(([x, y], i) => `${i === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`).join(' ')} Z`;
          })
          .join(' '),
      );
      const linePaths = f.lines.map((line) => {
        const coords = line.map(project);
        return coords.map(([x, y], i) => `${i === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
      });
      const pointCoords = f.points.map(project);
      return {
        feature: f,
        color: FEATURE_PALETTE[f.index % FEATURE_PALETTE.length],
        polygonPaths,
        linePaths,
        pointCoords,
      };
    });

    return {
      features,
      valid: true as const,
      W,
      H,
      bbox: rawBbox,
      shapes,
    };
  }, [data]);

  const selectedFeature =
    selectedIdx !== null && selectedIdx >= 0 && selectedIdx < projected.features.length
      ? projected.features[selectedIdx]
      : null;

  return (
    <div className="nb-geojson">
      <div className="nb-geojson-bar">
        <span className="nb-geojson-badge">{t('geoJsonBadge')}</span>
        <span className="nb-geojson-meta">
          {t('geoFeatureCount', { count: projected.features.length })}
          {projected.valid && (
            <span className="nb-geojson-bbox mono">
              {' '}
              [{projected.bbox.map((n) => n.toFixed(2)).join(', ')}]
            </span>
          )}
        </span>
        <div className="nb-geojson-tabs" role="group" aria-label={t('geoViewToggle')}>
          <button type="button" aria-pressed={mode === 'map'} onClick={() => setMode('map')}>
            <Icon name="globe" size={12} />
            <span>{t('geoMap')}</span>
          </button>
          <button type="button" aria-pressed={mode === 'json'} onClick={() => setMode('json')}>
            <Icon name="code" size={12} />
            <span>{t('jsonShort')}</span>
          </button>
        </div>
      </div>

      {mode === 'json' ? (
        <NotebookJsonTree data={data} rootLabel="GeoJSON" />
      ) : !projected.valid ? (
        <div className="nb-geojson-empty">{t('geoEmpty')}</div>
      ) : (
        <div className="nb-geojson-stage">
          <svg
            className="nb-geojson-svg"
            viewBox={`0 0 ${projected.W} ${projected.H}`}
            role="img"
            aria-label={t('geoMap')}
          >
            {/* Subtle reference grid */}
            <g className="nb-geojson-grid" strokeWidth="1">
              {[0.25, 0.5, 0.75].map((f) => (
                <g key={f}>
                  <line x1={projected.W * f} y1={12} x2={projected.W * f} y2={projected.H - 12} />
                  <line x1={12} y1={projected.H * f} x2={projected.W - 12} y2={projected.H * f} />
                </g>
              ))}
            </g>
            {projected.shapes.map((s) => {
              const isSelected = selectedIdx === s.feature.index;
              return (
                <g
                  key={s.feature.index}
                  className={`nb-geojson-feature ${isSelected ? 'is-selected' : ''}`}
                  onClick={() => setSelectedIdx((cur) => (cur === s.feature.index ? null : s.feature.index))}
                >
                  {s.polygonPaths.map((d, pi) => (
                    <path
                      key={`p-${pi}`}
                      d={d}
                      fill={s.color}
                      fillOpacity={isSelected ? 0.42 : 0.22}
                      fillRule="evenodd"
                      stroke={s.color}
                      strokeWidth={isSelected ? 2.2 : 1.4}
                    />
                  ))}
                  {s.linePaths.map((d, li) => (
                    <path
                      key={`l-${li}`}
                      d={d}
                      fill="none"
                      stroke={s.color}
                      strokeWidth={isSelected ? 3 : 2}
                      strokeLinecap="round"
                      strokeLinejoin="round"
                    />
                  ))}
                  {s.pointCoords.map(([cx, cy], ci) => (
                    <circle
                      key={`c-${ci}`}
                      cx={cx}
                      cy={cy}
                      r={isSelected ? 6 : 4.5}
                      fill={s.color}
                      stroke="var(--bg)"
                      strokeWidth="1.5"
                    />
                  ))}
                </g>
              );
            })}
          </svg>

          {selectedFeature && selectedFeature.properties && Object.keys(selectedFeature.properties).length > 0 && (
            <div className="nb-geojson-props">
              <div className="nb-geojson-props-head">
                <span>{t('geoFeatureLabel', { index: selectedFeature.index + 1 })}</span>
                <button type="button" className="nb-mini-btn" onClick={() => setSelectedIdx(null)}>
                  <Icon name="x" size={12} />
                </button>
              </div>
              <dl className="nb-geojson-props-list">
                {Object.entries(selectedFeature.properties).slice(0, 16).map(([k, v]) => (
                  <div key={k} className="nb-geojson-prop-row">
                    <dt>{k}</dt>
                    <dd className="mono">{typeof v === 'object' ? JSON.stringify(v) : String(v ?? '')}</dd>
                  </div>
                ))}
              </dl>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
