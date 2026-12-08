import React, { useRef, useEffect, useState, useMemo, useCallback, useDeferredValue } from 'react';
import * as d3 from 'd3';
import { ArrowUp, Check, ChevronRight, Copy, Folder, Grid2x2, Search } from 'lucide-react';
import { FileNode, TreemapColorBy } from '../types';
import { formatBytes, getExtensionColor, getFileClass, getFileClassColor } from '../api/client';

interface TreemapViewProps {
  rootNode: FileNode | null;
  focusPath?: string | null;
  shadingMode: 'cushion' | 'flat';
  colorBy: TreemapColorBy;
  minRectSize: number;
  onShadingChange: (mode: 'cushion' | 'flat') => void;
  onColorByChange: (mode: TreemapColorBy) => void;
  onFindDuplicates?: (scopePath: string) => void;
}

interface RenderRect {
  node: FileNode;
  drillTarget: FileNode | null;
  parentDir: FileNode | null;
  x0: number;
  y0: number;
  x1: number;
  y1: number;
  w: number;
  h: number;
  depth: number;
  color: string;
}

interface BranchBox {
  node: FileNode;
  x0: number;
  y0: number;
  w: number;
  h: number;
}

const GRID_DIM = 32;

function findNodeByPath(root: FileNode | null, targetPath: string | null | undefined): FileNode | null {
  if (!root || !targetPath) return null;
  if (root.path === targetPath) return root;
  if (root.children) {
    for (const c of root.children) {
      if (c.is_dir && (targetPath === c.path || targetPath.startsWith(c.path + '/'))) {
        const found = findNodeByPath(c, targetPath);
        if (found) return found;
      }
    }
  }
  return null;
}

export const TreemapView: React.FC<TreemapViewProps> = ({
  rootNode,
  focusPath,
  shadingMode,
  colorBy,
  minRectSize,
  onShadingChange,
  onColorByChange,
  onFindDuplicates,
}) => {
  const baseCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const overlayCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const containerRef = useRef<HTMLDivElement | null>(null);
  const tooltipRef = useRef<HTMLDivElement | null>(null);
  const hoveredRef = useRef<RenderRect | null>(null);

  const [canvasSize, setCanvasSize] = useState<{ width: number; height: number }>({ width: 0, height: 0 });
  const [currentZoomNode, setCurrentZoomNode] = useState<FileNode | null>(rootNode);
  const [hoveredRect, setHoveredRect] = useState<RenderRect | null>(null);
  const [selectedRect, setSelectedRect] = useState<RenderRect | null>(null);
  const [searchQuery, setSearchQuery] = useState('');
  const [copiedPath, setCopiedPath] = useState(false);

  useEffect(() => {
    const focused = findNodeByPath(rootNode, focusPath);
    setCurrentZoomNode(focused || rootNode);
    hoveredRef.current = null;
    setHoveredRect(null);
    setSelectedRect(null);
  }, [rootNode, focusPath]);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    const updateSize = () => {
      const w = Math.floor(el.clientWidth);
      const h = Math.floor(el.clientHeight);
      setCanvasSize((prev) => (prev.width === w && prev.height === h ? prev : { width: w, height: h }));
    };

    updateSize();
    const ro = new ResizeObserver(updateSize);
    ro.observe(el);
    return () => ro.disconnect();
  }, [rootNode]);

  const branchHue = useCallback((name: string): number => {
    let h = 0;
    for (let i = 0; i < name.length; i++) {
      h = (h << 5) - h + name.charCodeAt(i);
      h |= 0;
    }
    return Math.abs(h) % 360;
  }, []);

  // Compute D3 Squarified layout + O(1) 32x32 spatial hit-test grid
  const { rects, branchBoxes, spatialGrid } = useMemo<{
    rects: RenderRect[];
    branchBoxes: BranchBox[];
    spatialGrid: RenderRect[][];
  }>(() => {
    const emptyGrid: RenderRect[][] = [];
    if (!currentZoomNode || canvasSize.width <= 0 || canvasSize.height <= 0) {
      return { rects: [], branchBoxes: [], spatialGrid: emptyGrid };
    }

    // Visibility-pruned hierarchy. Laying out every file of a volume (millions of leaves)
    // froze the tab for seconds; anything below the minimum tile area is invisible anyway.
    // Each directory keeps children large enough to draw, and folds the rest into one
    // "small items" tile so proportions stay exact.
    const viewArea = canvasSize.width * canvasSize.height;
    const minArea = Math.max(1, minRectSize);
    const bytesThreshold = (minArea * Math.max(1, currentZoomNode.size)) / viewArea;
    const visibleKids = new Map<FileNode, FileNode[] | null>();
    const childrenOf = (d: FileNode): FileNode[] | null => {
      const cached = visibleKids.get(d);
      if (cached !== undefined) return cached;
      let result: FileNode[] | null = null;
      if (d.is_dir && d.children && d.children.length > 0 && (d === currentZoomNode || d.size >= bytesThreshold * 2)) {
        const kept: FileNode[] = [];
        let restSize = 0;
        let restAlloc = 0;
        let restItems = 0;
        for (const c of d.children) {
          if (c.size >= bytesThreshold) {
            kept.push(c);
          } else {
            restSize += c.size;
            restAlloc += c.allocated ?? c.size;
            restItems += c.is_dir ? Math.max(1, c.files || 0) : c.is_aggregate ? c.files || 1 : 1;
          }
        }
        if (restSize > 0) {
          kept.push({
            name: `${restItems.toLocaleString()} small items`,
            path: `${d.path}/\u2026`,
            is_dir: false,
            size: restSize,
            allocated: restAlloc,
            mtime: 0,
            ext: '[aggregate]',
            files: restItems,
            is_aggregate: true,
          });
        }
        result = kept.length > 0 ? kept : null;
      }
      visibleKids.set(d, result);
      return result;
    };

    const hierarchy = d3
      .hierarchy<FileNode>(currentZoomNode, childrenOf)
      .sum((d) => (visibleKids.get(d) ? 0 : d.size))
      .sort((a, b) => (b.value || 0) - (a.value || 0));

    const treemapLayout = d3
      .treemap<FileNode>()
      .size([canvasSize.width, canvasSize.height])
      .tile(d3.treemapSquarify.ratio(1.2))
      .paddingInner(1)
      .paddingOuter(1)
      .round(true);

    treemapLayout(hierarchy);

    const leaves: RenderRect[] = [];
    const branches: BranchBox[] = [];

    for (const child of hierarchy.children || []) {
      const box = child as d3.HierarchyRectangularNode<FileNode>;
      const w = box.x1 - box.x0;
      const h = box.y1 - box.y0;
      if (box.data.is_dir && w > 6 && h > 6) {
        branches.push({ node: box.data, x0: box.x0, y0: box.y0, w, h });
      }
    }

    const grid: RenderRect[][] = Array.from({ length: GRID_DIM * GRID_DIM }, () => []);
    const cellW = canvasSize.width / GRID_DIM;
    const cellH = canvasSize.height / GRID_DIM;

    for (const rawLeaf of hierarchy.leaves()) {
      const leaf = rawLeaf as d3.HierarchyRectangularNode<FileNode>;
      const w = leaf.x1 - leaf.x0;
      const h = leaf.y1 - leaf.y0;
      if (w <= 0 || h <= 0 || w * h < minArea) continue;

      const ancestors = leaf.ancestors();
      const topBranch = ancestors.find((a) => a.depth === 1 && a.data.is_dir)?.data || null;
      const parentDir = leaf.parent && leaf.parent.data !== currentZoomNode ? leaf.parent.data : null;

      let color = '#6b7280';
      if (leaf.data.is_aggregate) {
        color = getExtensionColor('[aggregate]');
      } else if (leaf.data.is_dir) {
        color = getExtensionColor('[folder]');
      } else if (colorBy === 'extension') {
        color = getExtensionColor(leaf.data.ext || '[no extension]');
      } else if (colorBy === 'class') {
        color = getFileClassColor(leaf.data);
      } else if (colorBy === 'folder') {
        const key = topBranch?.name || leaf.parent?.data.name || leaf.data.name;
        color = `hsl(${branchHue(key)}, 54%, 44%)`;
      } else if (colorBy === 'depth') {
        const lightness = Math.max(24, 60 - leaf.depth * 6);
        color = `hsl(152, 42%, ${lightness}%)`;
      }

      const rr: RenderRect = {
        node: leaf.data,
        drillTarget: topBranch || (leaf.data.is_dir ? leaf.data : null),
        parentDir,
        x0: leaf.x0,
        y0: leaf.y0,
        x1: leaf.x1,
        y1: leaf.y1,
        w,
        h,
        depth: leaf.depth,
        color,
      };
      leaves.push(rr);

      const gx0 = Math.max(0, Math.min(GRID_DIM - 1, Math.floor(rr.x0 / cellW)));
      const gx1 = Math.max(0, Math.min(GRID_DIM - 1, Math.floor(rr.x1 / cellW)));
      const gy0 = Math.max(0, Math.min(GRID_DIM - 1, Math.floor(rr.y0 / cellH)));
      const gy1 = Math.max(0, Math.min(GRID_DIM - 1, Math.floor(rr.y1 / cellH)));
      for (let gy = gy0; gy <= gy1; gy++) {
        for (let gx = gx0; gx <= gx1; gx++) {
          grid[gy * GRID_DIM + gx].push(rr);
        }
      }
    }

    return { rects: leaves, branchBoxes: branches, spatialGrid: grid };
  }, [currentZoomNode, canvasSize, colorBy, minRectSize, branchHue]);

  const normalizedQuery = searchQuery.trim().toLowerCase();
  const deferredQuery = useDeferredValue(normalizedQuery);

  const matchCount = useMemo(() => {
    if (!normalizedQuery) return 0;
    let count = 0;
    for (const r of rects) {
      if (
        r.node.name.toLowerCase().includes(normalizedQuery) ||
        r.node.path.toLowerCase().includes(normalizedQuery)
      ) {
        count++;
      }
    }
    return count;
  }, [rects, normalizedQuery]);

  // Base Canvas Layer: 2-axis parabolic pillow cushion shading + inline labels
  useEffect(() => {
    const canvas = baseCanvasRef.current;
    if (!canvas || canvasSize.width <= 0 || canvasSize.height <= 0) return;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    const { width, height } = canvasSize;
    const dpr = window.devicePixelRatio || 1;

    canvas.width = width * dpr;
    canvas.height = height * dpr;
    canvas.style.width = `${width}px`;
    canvas.style.height = `${height}px`;

    ctx.resetTransform();
    ctx.scale(dpr, dpr);
    ctx.clearRect(0, 0, width, height);

    const isCushion = shadingMode === 'cushion';
    const hasSearch = deferredQuery.length > 0;

    for (const r of rects) {
      const isMatch =
        hasSearch &&
        (r.node.name.toLowerCase().includes(deferredQuery) ||
          r.node.path.toLowerCase().includes(deferredQuery));

      ctx.globalAlpha = hasSearch && !isMatch ? 0.16 : 1;
      ctx.fillStyle = r.color;
      ctx.fillRect(r.x0, r.y0, r.w, r.h);

      // True 2-axis parabolic pillow bevel. Gradients are skipped for tiny tiles: they are
      // the vast majority of tiles, cost two gradient objects each, and the shading is not
      // perceptible below ~8px.
      if (isCushion && r.w > 8 && r.h > 8) {
        const vGrad = ctx.createLinearGradient(r.x0, r.y0, r.x0, r.y1);
        vGrad.addColorStop(0, 'rgba(255, 255, 255, 0.28)');
        vGrad.addColorStop(0.22, 'rgba(255, 255, 255, 0.06)');
        vGrad.addColorStop(0.7, 'rgba(0, 0, 0, 0.05)');
        vGrad.addColorStop(1, 'rgba(0, 0, 0, 0.36)');
        ctx.fillStyle = vGrad;
        ctx.fillRect(r.x0, r.y0, r.w, r.h);

        const hGrad = ctx.createLinearGradient(r.x0, r.y0, r.x1, r.y0);
        hGrad.addColorStop(0, 'rgba(255, 255, 255, 0.2)');
        hGrad.addColorStop(0.22, 'rgba(255, 255, 255, 0.03)');
        hGrad.addColorStop(0.75, 'rgba(0, 0, 0, 0.04)');
        hGrad.addColorStop(1, 'rgba(0, 0, 0, 0.32)');
        ctx.fillStyle = hGrad;
        ctx.fillRect(r.x0, r.y0, r.w, r.h);
      }

      if (r.w > 2 && r.h > 2) {
        ctx.strokeStyle = isMatch ? '#fbbf24' : 'rgba(0, 0, 0, 0.42)';
        ctx.lineWidth = isMatch ? 1.5 : 0.5;
        ctx.strokeRect(r.x0, r.y0, r.w, r.h);
      }

      if (r.w >= 68 && r.h >= 22) {
        ctx.save();
        ctx.beginPath();
        ctx.rect(r.x0 + 4, r.y0 + 3, r.w - 8, r.h - 6);
        ctx.clip();
        ctx.font = '500 11px -apple-system, BlinkMacSystemFont, "Inter", "Segoe UI", sans-serif';
        ctx.textBaseline = 'top';
        ctx.fillStyle = 'rgba(0, 0, 0, 0.58)';
        ctx.fillText(r.node.name, r.x0 + 6, r.y0 + 6);
        ctx.fillStyle = 'rgba(255, 255, 255, 0.94)';
        ctx.fillText(r.node.name, r.x0 + 5, r.y0 + 5);
        if (r.h >= 38 && r.w >= 88) {
          ctx.font = '400 10px ui-monospace, SFMono-Regular, Menlo, monospace';
          ctx.fillStyle = 'rgba(255, 255, 255, 0.78)';
          ctx.fillText(formatBytes(r.node.size), r.x0 + 5, r.y0 + 20);
        }
        ctx.restore();
      }
    }

    ctx.globalAlpha = 1;

    if (!hasSearch) {
      ctx.strokeStyle = 'rgba(255, 255, 255, 0.16)';
      ctx.lineWidth = 1;
      for (const b of branchBoxes) {
        ctx.strokeRect(b.x0 + 0.5, b.y0 + 0.5, b.w - 1, b.h - 1);
      }
    }
  }, [rects, branchBoxes, canvasSize, shadingMode, deferredQuery]);

  // Overlay Canvas Layer: <0.2ms hover/selection drawing
  useEffect(() => {
    const canvas = overlayCanvasRef.current;
    if (!canvas || canvasSize.width <= 0 || canvasSize.height <= 0) return;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    const { width, height } = canvasSize;
    const dpr = window.devicePixelRatio || 1;

    if (canvas.width !== width * dpr || canvas.height !== height * dpr) {
      canvas.width = width * dpr;
      canvas.height = height * dpr;
      canvas.style.width = `${width}px`;
      canvas.style.height = `${height}px`;
    }

    ctx.resetTransform();
    ctx.scale(dpr, dpr);
    ctx.clearRect(0, 0, width, height);

    if (hoveredRect) {
      if (hoveredRect.drillTarget) {
        const branch = branchBoxes.find((b) => b.node === hoveredRect.drillTarget);
        if (branch) {
          ctx.strokeStyle = 'rgba(255, 255, 255, 0.42)';
          ctx.lineWidth = 1.5;
          ctx.strokeRect(branch.x0 + 0.5, branch.y0 + 0.5, branch.w - 1, branch.h - 1);
        }
      }
      ctx.strokeStyle = '#ffffff';
      ctx.lineWidth = 2;
      ctx.strokeRect(
        hoveredRect.x0 + 0.5,
        hoveredRect.y0 + 0.5,
        Math.max(1, hoveredRect.w - 1),
        Math.max(1, hoveredRect.h - 1),
      );
    }

    if (selectedRect) {
      ctx.strokeStyle = '#74c69d';
      ctx.lineWidth = 2.5;
      ctx.strokeRect(
        selectedRect.x0 + 0.5,
        selectedRect.y0 + 0.5,
        Math.max(1, selectedRect.w - 1),
        Math.max(1, selectedRect.h - 1),
      );
    }
  }, [hoveredRect, selectedRect, branchBoxes, canvasSize]);

  // O(1) Spatial Grid hit-testing + zero-rerender DOM tooltip positioning
  const handleMouseMove = (e: React.MouseEvent<HTMLCanvasElement>) => {
    const canvas = overlayCanvasRef.current;
    if (!canvas || canvasSize.width <= 0 || canvasSize.height <= 0 || spatialGrid.length === 0) return;
    const rect = canvas.getBoundingClientRect();
    const x = e.clientX - rect.left;
    const y = e.clientY - rect.top;

    const gx = Math.max(0, Math.min(GRID_DIM - 1, Math.floor((x / canvasSize.width) * GRID_DIM)));
    const gy = Math.max(0, Math.min(GRID_DIM - 1, Math.floor((y / canvasSize.height) * GRID_DIM)));
    const bucket = spatialGrid[gy * GRID_DIM + gx];
    let hit: RenderRect | null = null;
    for (let i = 0; i < bucket.length; i++) {
      const r = bucket[i];
      if (x >= r.x0 && x <= r.x1 && y >= r.y0 && y <= r.y1) {
        hit = r;
        break;
      }
    }

    if (hit !== hoveredRef.current) {
      hoveredRef.current = hit;
      setHoveredRect(hit);
    }

    if (tooltipRef.current) {
      if (hit) {
        const tx = Math.max(8, Math.min(window.innerWidth - 416, e.clientX + 14));
        const ty = Math.max(8, Math.min(window.innerHeight - 176, e.clientY + 14));
        tooltipRef.current.style.transform = `translate3d(${tx}px, ${ty}px, 0)`;
        tooltipRef.current.style.opacity = '1';
      } else {
        tooltipRef.current.style.opacity = '0';
      }
    }
  };

  const handleMouseLeave = () => {
    if (hoveredRef.current !== null) {
      hoveredRef.current = null;
      setHoveredRect(null);
    }
    if (tooltipRef.current) {
      tooltipRef.current.style.opacity = '0';
    }
  };

  const handleClick = () => {
    if (hoveredRef.current) {
      setSelectedRect(hoveredRef.current);
      setCopiedPath(false);
    }
  };

  const zoomToNode = useCallback((target: FileNode | null) => {
    if (!target) return;
    setCurrentZoomNode(target);
    hoveredRef.current = null;
    setHoveredRect(null);
    setSelectedRect(null);
  }, []);

  const handleDoubleClick = (e: React.MouseEvent<HTMLCanvasElement>) => {
    const hit = hoveredRef.current;
    if (!hit) return;
    const nextTarget = e.shiftKey ? hit.parentDir : hit.drillTarget;
    if (nextTarget && nextTarget !== currentZoomNode) {
      zoomToNode(nextTarget);
    }
  };

  // Path-guided descent: O(depth x siblings) instead of a DFS over the whole tree per zoom.
  const breadcrumbs = useMemo(() => {
    if (!rootNode || !currentZoomNode) return [];
    const chain: FileNode[] = [rootNode];
    const target = currentZoomNode.path;
    let cur = rootNode;
    while (cur !== currentZoomNode && cur.children) {
      const next = cur.children.find(
        (c) => c.is_dir && (c === currentZoomNode || target === c.path || target.startsWith(c.path + '/')),
      );
      if (!next) break;
      chain.push(next);
      cur = next;
    }
    return chain;
  }, [rootNode, currentZoomNode]);

  const navigateParent = useCallback(() => {
    if (breadcrumbs.length >= 2) {
      zoomToNode(breadcrumbs[breadcrumbs.length - 2]);
    }
  }, [breadcrumbs, zoomToNode]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (document.querySelector('dialog[open]')) return;
      if (document.activeElement?.tagName === 'INPUT' || document.activeElement?.tagName === 'SELECT') {
        if (e.key === 'Escape') {
          setSearchQuery('');
          (document.activeElement as HTMLElement).blur();
        }
        return;
      }
      if (e.key === 'Backspace' || (e.altKey && e.key === 'ArrowUp')) {
        e.preventDefault();
        navigateParent();
      } else if (e.key === 'Escape') {
        setSelectedRect(null);
        setSearchQuery('');
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [navigateParent]);

  const handleCopySelected = () => {
    if (!selectedRect) return;
    navigator.clipboard?.writeText(selectedRect.node.path).then(() => {
      setCopiedPath(true);
      setTimeout(() => setCopiedPath(false), 1600);
    });
  };

  if (!rootNode) {
    return (
      <div className="empty-state">
        <Grid2x2 size={28} strokeWidth={1.5} />
        <div className="empty-state-title">No scan loaded</div>
        <div className="empty-state-desc">
          Select a volume or folder path in the toolbar and click Scan to generate a treemap.
        </div>
      </div>
    );
  }

  return (
    <div className="treemap-view-wrapper">
      <div className="treemap-bar">
        <div className="breadcrumbs" aria-label="Folder breadcrumbs">
          {breadcrumbs.map((crumb, idx) => (
            <React.Fragment key={crumb.path}>
              {idx > 0 && (
                <span className="crumb-sep" aria-hidden="true">
                  <ChevronRight size={14} strokeWidth={1.5} />
                </span>
              )}
              <button
                type="button"
                className={`crumb-btn ${idx === breadcrumbs.length - 1 ? 'active' : ''}`}
                onClick={() => idx < breadcrumbs.length - 1 && zoomToNode(crumb)}
                title={crumb.path}
              >
                {crumb.name || crumb.path}
              </button>
            </React.Fragment>
          ))}
          {currentZoomNode && (
            <span className="zoom-meta tabular">
              · {formatBytes(currentZoomNode.size)} · {(currentZoomNode.files || 0).toLocaleString()} files
            </span>
          )}
        </div>

        <div className="treemap-bar-actions">
          {normalizedQuery && (
            <span className="match-count tabular">
              {matchCount.toLocaleString()} {matchCount === 1 ? 'match' : 'matches'}
            </span>
          )}
          <input
            type="search"
            data-view-search
            className="dsm-input dsm-search-sm"
            placeholder="Filter view"
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            aria-label="Highlight matching files in treemap"
          />

          <div className="seg-control" role="group" aria-label="Shading mode">
            <button
              type="button"
              className={`seg-btn ${shadingMode === 'cushion' ? 'active' : ''}`}
              onClick={() => onShadingChange('cushion')}
            >
              Cushion
            </button>
            <button
              type="button"
              className={`seg-btn ${shadingMode === 'flat' ? 'active' : ''}`}
              onClick={() => onShadingChange('flat')}
            >
              Flat
            </button>
          </div>

          <select
            className="dsm-select"
            style={{ height: '28px', fontSize: '12px' }}
            value={colorBy}
            onChange={(e) => onColorByChange(e.target.value as TreemapColorBy)}
            aria-label="Color treemap by"
          >
            <option value="extension">By extension</option>
            <option value="class">By file class</option>
            <option value="folder">By branch</option>
            <option value="depth">By depth</option>
          </select>

          <button
            type="button"
            className="dsm-btn dsm-btn-sm"
            disabled={breadcrumbs.length < 2}
            onClick={navigateParent}
          >
            <ArrowUp size={14} strokeWidth={1.5} />
            <span>Up</span>
          </button>
        </div>
      </div>

      <div className="treemap-canvas-container" ref={containerRef}>
        <canvas ref={baseCanvasRef} className="treemap-canvas-layer" />
        <canvas
          ref={overlayCanvasRef}
          className="treemap-canvas-layer"
          onMouseMove={handleMouseMove}
          onMouseLeave={handleMouseLeave}
          onClick={handleClick}
          onDoubleClick={handleDoubleClick}
        />

        <div
          ref={tooltipRef}
          className="treemap-tooltip"
          style={{ left: 0, top: 0, opacity: 0, willChange: 'transform' }}
        >
          {hoveredRect && (
            <>
              <div className="tt-name">{hoveredRect.node.name}</div>
              <div className="tt-row">
                <span>{hoveredRect.node.is_aggregate ? 'In folder' : 'Path'}</span>
                <strong className="mono">
                  {hoveredRect.node.is_aggregate
                    ? hoveredRect.node.path.slice(0, -2) || '/'
                    : hoveredRect.node.path}
                </strong>
              </div>
              <div className="tt-row">
                <span>Logical size</span>
                <strong className="tabular">{formatBytes(hoveredRect.node.size)}</strong>
              </div>
              <div className="tt-row">
                <span>Allocated</span>
                <strong className="tabular">{formatBytes(hoveredRect.node.allocated ?? hoveredRect.node.size)}</strong>
              </div>
              {hoveredRect.node.is_aggregate ? (
                <div className="tt-row">
                  <span>Contents</span>
                  <strong>Grouped: too small to draw at this zoom</strong>
                </div>
              ) : (
                <>
                  <div className="tt-row">
                    <span>Type</span>
                    <strong className="mono">
                      {hoveredRect.node.is_dir
                        ? `Folder · ${(hoveredRect.node.files || 0).toLocaleString()} files`
                        : hoveredRect.node.ext || '[no extension]'}
                    </strong>
                  </div>
                  {colorBy === 'class' && !hoveredRect.node.is_dir && (
                    <div className="tt-row">
                      <span>Class</span>
                      <strong>{getFileClass(hoveredRect.node)}</strong>
                    </div>
                  )}
                  <div className="tt-row">
                    <span>Modified</span>
                    <strong className="tabular">{new Date(hoveredRect.node.mtime * 1000).toLocaleString()}</strong>
                  </div>
                </>
              )}
            </>
          )}
        </div>
      </div>

      <div className="treemap-footer">
        {selectedRect ? (
          <>
            <span className="treemap-footer-path">
              <strong className="mono">{selectedRect.node.path}</strong>
              {' · '}
              <span className="tabular">{formatBytes(selectedRect.node.size)}</span>
            </span>
            <div style={{ display: 'flex', gap: '6px', flexShrink: 0 }}>
              <button type="button" className="dsm-btn dsm-btn-sm" onClick={handleCopySelected}>
                {copiedPath ? <Check size={13} strokeWidth={1.5} /> : <Copy size={13} strokeWidth={1.5} />}
                <span>{copiedPath ? 'Copied' : 'Copy path'}</span>
              </button>
              {selectedRect.parentDir && (
                <button
                  type="button"
                  className="dsm-btn dsm-btn-sm"
                  onClick={() => zoomToNode(selectedRect.parentDir)}
                >
                  <Folder size={13} strokeWidth={1.5} />
                  <span>Zoom to folder</span>
                </button>
              )}
              {onFindDuplicates && !selectedRect.node.is_aggregate && (
                <button
                  type="button"
                  className="dsm-btn dsm-btn-sm"
                  onClick={() => {
                    const scope = selectedRect.node.is_dir
                      ? selectedRect.node.path
                      : selectedRect.parentDir?.path || currentZoomNode?.path;
                    if (scope) onFindDuplicates(scope);
                  }}
                >
                  <Search size={13} strokeWidth={1.5} />
                  <span>Find duplicates here</span>
                </button>
              )}
            </div>
          </>
        ) : (
          <span>
            Click block to inspect · Double-click to step into folder · <span className="keycap">Backspace</span> parent · <span className="keycap">/</span> filter
          </span>
        )}
      </div>
    </div>
  );
};
