import React, { useState, useMemo, useEffect, useDeferredValue } from 'react';
import { ArrowDown, ArrowUp, Check, Copy, FileText } from 'lucide-react';
import { FileNode } from '../types';
import { formatBytes, getExtensionColor } from '../api/client';

interface FileListProps {
  rootNode: FileNode | null;
  initialExt?: string;
}

type SortKey = 'name' | 'ext' | 'size' | 'allocated' | 'mtime';

export const FileList: React.FC<FileListProps> = ({ rootNode, initialExt }) => {
  const [filterText, setFilterText] = useState('');
  const [extFilter, setExtFilter] = useState(initialExt || '');
  const [minSizeMB, setMinSizeMB] = useState<number>(0);
  const [minAgeDays, setMinAgeDays] = useState<number>(0);
  const [limit, setLimit] = useState(200);
  const [sortBy, setSortBy] = useState<SortKey>('size');
  const [sortAsc, setSortAsc] = useState(false);
  const [copiedPath, setCopiedPath] = useState<string | null>(null);

  useEffect(() => {
    if (initialExt !== undefined) {
      setExtFilter(initialExt);
      setLimit(200);
    }
  }, [initialExt]);

  const handleCopyPath = (path: string) => {
    navigator.clipboard?.writeText(path).then(() => {
      setCopiedPath(path);
      setTimeout(() => setCopiedPath((prev) => (prev === path ? null : prev)), 1500);
    });
  };

  // Collected once per snapshot and pre-sorted largest first. Grouped "smaller items"
  // nodes are not real files and are excluded.
  const allFiles = useMemo(() => {
    if (!rootNode) return [];
    const list: FileNode[] = [];
    const stack: FileNode[] = [rootNode];
    while (stack.length) {
      const n = stack.pop()!;
      if (!n.is_dir) {
        if (!n.is_aggregate) list.push(n);
      } else if (n.children) {
        for (const c of n.children) stack.push(c);
      }
    }
    list.sort((a, b) => b.size - a.size);
    return list;
  }, [rootNode]);

  // Deferred inputs keep typing responsive on volumes with millions of files.
  const deferredFilter = useDeferredValue(filterText);
  const deferredExt = useDeferredValue(extFilter);

  const { matchedFiles, matchedBytes } = useMemo(() => {
    const minBytes = minSizeMB * 1024 * 1024;
    const cutoffSec = minAgeDays > 0 ? Math.floor(Date.now() / 1000) - minAgeDays * 86400 : 0;
    const normFilter = deferredFilter.trim().toLowerCase();
    let normExt = deferredExt.trim().toLowerCase();
    if (normExt && !normExt.startsWith('.') && normExt !== '[no extension]') {
      normExt = `.${normExt}`;
    }

    const noFilters = !minBytes && !cutoffSec && !normExt && !normFilter;
    const matched = noFilters
      ? allFiles
      : allFiles.filter((f) => {
          if (f.size < minBytes) return false;
          if (cutoffSec > 0 && (!f.mtime || f.mtime > cutoffSec)) return false;
          if (normExt && (f.ext || '[no extension]').toLowerCase() !== normExt) return false;
          if (normFilter && !f.name.toLowerCase().includes(normFilter) && !f.path.toLowerCase().includes(normFilter)) {
            return false;
          }
          return true;
        });

    let bytes = 0;
    for (let i = 0; i < matched.length; i++) {
      bytes += matched[i].size;
    }

    if (sortBy === 'size') {
      // allFiles is already size-descending; filtering preserves that order.
      return { matchedFiles: sortAsc ? [...matched].reverse() : matched, matchedBytes: bytes };
    }
    const sorted = [...matched];
    sorted.sort((a, b) => {
      let cmp = 0;
      switch (sortBy) {
        case 'name':
          cmp = (a.name || '').localeCompare(b.name || '');
          break;
        case 'ext':
          cmp = (a.ext || '').localeCompare(b.ext || '');
          break;
        case 'allocated':
          cmp = (a.allocated ?? a.size) - (b.allocated ?? b.size);
          break;
        case 'mtime':
          cmp = (a.mtime || 0) - (b.mtime || 0);
          break;
      }
      return sortAsc ? cmp : -cmp;
    });
    return { matchedFiles: sorted, matchedBytes: bytes };
  }, [allFiles, deferredFilter, deferredExt, minSizeMB, minAgeDays, sortBy, sortAsc]);

  const visibleFiles = useMemo(() => matchedFiles.slice(0, limit), [matchedFiles, limit]);
  const totalMatches = matchedFiles.length;
  const hasActiveFilters = Boolean(filterText || extFilter || minSizeMB > 0 || minAgeDays > 0);

  const handleResetFilters = () => {
    setFilterText('');
    setExtFilter('');
    setMinSizeMB(0);
    setMinAgeDays(0);
    setLimit(200);
  };

  const handleSort = (col: SortKey) => {
    if (sortBy === col) {
      setSortAsc(!sortAsc);
    } else {
      setSortBy(col);
      setSortAsc(col === 'name' || col === 'ext');
    }
  };

  const ariaSortFor = (col: SortKey): 'ascending' | 'descending' | 'none' =>
    sortBy === col ? (sortAsc ? 'ascending' : 'descending') : 'none';

  const SortIcon = ({ col }: { col: SortKey }) => {
    if (sortBy !== col) return null;
    return sortAsc ? <ArrowUp size={12} strokeWidth={1.75} aria-hidden="true" /> : <ArrowDown size={12} strokeWidth={1.75} aria-hidden="true" />;
  };

  if (!rootNode) {
    return (
      <div className="empty-state">
        <FileText size={28} strokeWidth={1.5} aria-hidden="true" />
        <div className="empty-state-title">No scan loaded</div>
        <div className="empty-state-desc">
          Run a scan to inspect and filter the largest individual files on your storage pool.
        </div>
      </div>
    );
  }

  return (
    <div className="table-view-container">
      <div className="table-filter-bar">
        <input
          type="search"
          data-view-search
          className="dsm-input"
          placeholder="Search files"
          aria-label="Search files by name or path"
          value={filterText}
          onChange={(e) => {
            setFilterText(e.target.value);
            setLimit(200);
          }}
        />
        <input
          type="text"
          className="dsm-input"
          style={{ width: '132px' }}
          placeholder="Ext (.mkv)"
          aria-label="Filter by file extension"
          value={extFilter}
          onChange={(e) => {
            setExtFilter(e.target.value);
            setLimit(200);
          }}
        />
        <select
          className="dsm-select"
          value={minSizeMB}
          onChange={(e) => {
            setMinSizeMB(Number(e.target.value));
            setLimit(200);
          }}
          aria-label="Minimum file size"
        >
          <option value={0}>Any size</option>
          <option value={10}>Over 10 MB</option>
          <option value={100}>Over 100 MB</option>
          <option value={1024}>Over 1 GB</option>
          <option value={10240}>Over 10 GB</option>
        </select>
        <select
          className="dsm-select"
          value={minAgeDays}
          onChange={(e) => {
            setMinAgeDays(Number(e.target.value));
            setLimit(200);
          }}
          aria-label="Modified age"
        >
          <option value={0}>Any age</option>
          <option value={30}>Older than 30 days</option>
          <option value={180}>Older than 6 months</option>
          <option value={365}>Older than 1 year</option>
          <option value={730}>Older than 2 years</option>
        </select>
        {hasActiveFilters && (
          <button type="button" className="dsm-btn dsm-btn-sm" onClick={handleResetFilters}>
            Reset
          </button>
        )}
        <span className="text-muted tabular" style={{ fontSize: '12px' }}>
          Showing {visibleFiles.length.toLocaleString()} of {totalMatches.toLocaleString()} files · {formatBytes(matchedBytes)}
        </span>
      </div>

      <div tabIndex={0} role="region" aria-label="Files list" className="table-scroll-wrapper">
        <table className="dsm-table">
          <thead>
            <tr>
              <th scope="col" className="sortable" aria-sort={ariaSortFor('name')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('name')}>
                  <span>File name</span> <SortIcon col="name" />
                </button>
              </th>
              <th scope="col">Path</th>
              <th scope="col" style={{ width: '120px' }} className="sortable" aria-sort={ariaSortFor('ext')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('ext')}>
                  <span>Type</span> <SortIcon col="ext" />
                </button>
              </th>
              <th scope="col" style={{ width: '108px' }} className="sortable num" aria-sort={ariaSortFor('size')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('size')}>
                  <span>Size</span> <SortIcon col="size" />
                </button>
              </th>
              <th scope="col" style={{ width: '108px' }} className="sortable num" aria-sort={ariaSortFor('allocated')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('allocated')}>
                  <span>Allocated</span> <SortIcon col="allocated" />
                </button>
              </th>
              <th scope="col" style={{ width: '112px' }} className="sortable num" aria-sort={ariaSortFor('mtime')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('mtime')}>
                  <span>Modified</span> <SortIcon col="mtime" />
                </button>
              </th>
            </tr>
          </thead>
          <tbody>
            {visibleFiles.map((file) => (
              <tr key={file.path}>
                <td>{file.name}</td>
                <td className="mono text-muted" title={file.path}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
                    <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>{file.path}</span>
                    <button
                      type="button"
                      className="row-action-btn"
                      onClick={() => handleCopyPath(file.path)}
                      aria-label={`Copy path ${file.path}`}
                      title="Copy path"
                    >
                      {copiedPath === file.path ? <Check size={12} aria-hidden="true" /> : <Copy size={12} aria-hidden="true" />}
                    </button>
                  </div>
                </td>
                <td>
                  <span className="tag-ext">
                    <span className="color-dot" style={{ backgroundColor: getExtensionColor(file.ext) }} aria-hidden="true" />
                    {file.ext || '—'}
                  </span>
                </td>
                <td className="num tabular">{formatBytes(file.size)}</td>
                <td className="num tabular text-muted">{formatBytes(file.allocated ?? file.size)}</td>
                <td className="num tabular text-muted">
                  {file.mtime ? new Date(file.mtime * 1000).toLocaleDateString() : '—'}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {totalMatches > visibleFiles.length && (
        <div className="table-footer-bar">
          <span className="tabular">
            {(totalMatches - visibleFiles.length).toLocaleString()} additional matching files hidden
          </span>
          <button
            type="button"
            className="dsm-btn dsm-btn-sm"
            onClick={() => setLimit((l) => l + 200)}
          >
            Load 200 more
          </button>
        </div>
      )}
    </div>
  );
};
