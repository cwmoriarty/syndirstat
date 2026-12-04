import React, { useState, useMemo } from 'react';
import { ArrowDown, ArrowUp, Tag } from 'lucide-react';
import { ExtensionStat } from '../types';
import { formatBytes, getExtensionColor } from '../api/client';

interface FileTypesProps {
  extensions: ExtensionStat[];
  onSelectExtension?: (ext: string) => void;
}

type SortKey = 'ext' | 'size' | 'allocated' | 'count';

export const FileTypes: React.FC<FileTypesProps> = ({ extensions, onSelectExtension }) => {
  const [filterText, setFilterText] = useState('');
  const [sortBy, setSortBy] = useState<SortKey>('size');
  const [sortAsc, setSortAsc] = useState(false);

  const sortedExtensions = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    const list = q ? extensions.filter((e) => e.ext.toLowerCase().includes(q)) : [...extensions];
    list.sort((a, b) => {
      let cmp = 0;
      switch (sortBy) {
        case 'ext':
          cmp = a.ext.localeCompare(b.ext);
          break;
        case 'size':
          cmp = a.size - b.size;
          break;
        case 'allocated':
          cmp = a.allocated - b.allocated;
          break;
        case 'count':
          cmp = a.count - b.count;
          break;
      }
      return sortAsc ? cmp : -cmp;
    });
    return list;
  }, [extensions, filterText, sortBy, sortAsc]);

  const handleSort = (col: SortKey) => {
    if (sortBy === col) {
      setSortAsc(!sortAsc);
    } else {
      setSortBy(col);
      setSortAsc(col === 'ext');
    }
  };

  const ariaSortFor = (col: SortKey): 'ascending' | 'descending' | 'none' =>
    sortBy === col ? (sortAsc ? 'ascending' : 'descending') : 'none';

  const SortIcon = ({ col }: { col: SortKey }) => {
    if (sortBy !== col) return null;
    return sortAsc ? <ArrowUp size={12} strokeWidth={1.75} aria-hidden="true" /> : <ArrowDown size={12} strokeWidth={1.75} aria-hidden="true" />;
  };

  if (extensions.length === 0) {
    return (
      <div className="empty-state">
        <Tag size={28} strokeWidth={1.5} aria-hidden="true" />
        <div className="empty-state-title">No file type data</div>
        <div className="empty-state-desc">
          Run a scan to see storage consumption grouped by file extension.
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
          placeholder="Filter extensions"
          aria-label="Filter file extensions"
          value={filterText}
          onChange={(e) => setFilterText(e.target.value)}
        />
        <span className="text-muted tabular" style={{ fontSize: '12px' }}>
          {sortedExtensions.length.toLocaleString()} extensions
        </span>
      </div>

      <div tabIndex={0} role="region" aria-label="File types breakdown" className="table-scroll-wrapper">
        <table className="dsm-table">
          <thead>
            <tr>
              <th scope="col" style={{ width: '160px' }} className="sortable" aria-sort={ariaSortFor('ext')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('ext')}>
                  <span>Extension</span> <SortIcon col="ext" />
                </button>
              </th>
              <th scope="col" style={{ width: '200px' }}>Share</th>
              <th scope="col" style={{ width: '120px' }} className="sortable num" aria-sort={ariaSortFor('size')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('size')}>
                  <span>Logical size</span> <SortIcon col="size" />
                </button>
              </th>
              <th scope="col" style={{ width: '120px' }} className="sortable num" aria-sort={ariaSortFor('allocated')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('allocated')}>
                  <span>Allocated</span> <SortIcon col="allocated" />
                </button>
              </th>
              <th scope="col" style={{ width: '100px' }} className="sortable num" aria-sort={ariaSortFor('count')}>
                <button type="button" className="th-sort-btn" onClick={() => handleSort('count')}>
                  <span>Files</span> <SortIcon col="count" />
                </button>
              </th>
            </tr>
          </thead>
          <tbody>
            {sortedExtensions.map((ext) => (
              <tr
                key={ext.ext}
                className={onSelectExtension ? 'clickable-row' : undefined}
                onClick={() => onSelectExtension?.(ext.ext)}
                title={onSelectExtension ? `View all ${ext.ext} files` : undefined}
              >
                <td>
                  <span className="tag-ext">
                    <span className="color-dot" style={{ backgroundColor: getExtensionColor(ext.ext) }} />
                    {ext.ext}
                  </span>
                </td>
                <td>
                  <div className="pct-bar-wrap">
                    <div className="pct-bar-track">
                      <div
                        className="pct-bar-fill"
                        style={{
                          width: `${Math.min(100, ext.percentage)}%`,
                          backgroundColor: getExtensionColor(ext.ext),
                        }}
                      />
                    </div>
                    <span className="pct-val">{ext.percentage.toFixed(1)}%</span>
                  </div>
                </td>
                <td className="num tabular">{formatBytes(ext.size)}</td>
                <td className="num tabular text-muted">{formatBytes(ext.allocated)}</td>
                <td className="num tabular">{ext.count.toLocaleString()}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
};
