// Small building blocks every page uses, styled by styling/codex-dark/theme.css. Apps keep it
// at src/components/ui.tsx and add their own pieces below the shared ones.
import React, { useState } from 'react';
import { Image as ImageIcon } from 'lucide-react';
import { toAssetUrl } from '../lib/format';

/** A page's title row: title, an optional line under it, and the page's buttons on the right. */
export const ViewHeader: React.FC<{
  title: string;
  subtitle?: string;
  actions?: React.ReactNode;
}> = ({ title, subtitle, actions }) => (
  <div className="view-header">
    <div>
      <h2>{title}</h2>
      {subtitle && <div className="view-subtitle">{subtitle}</div>}
    </div>
    {actions && <div className="view-actions">{actions}</div>}
  </div>
);

/** A group heading inside a page or Settings ("Theme", "Updates", "About"). */
export const SectionTitle: React.FC<{ children: React.ReactNode }> = ({ children }) => (
  <div className="section-title">{children}</div>
);

export type BadgeTone = 'muted' | 'warn' | 'ok' | 'danger' | 'info';

/** A short state label. Only problems get a color; good and neutral states stay quiet. */
export const Badge: React.FC<{ children: React.ReactNode; tone?: BadgeTone }> = ({
  children,
  tone = 'muted',
}) => {
  // TruongPhoto also marks suggestions and HDR with the info color.
  const toneClass =
    tone === 'warn'
      ? 'badge-warn'
      : tone === 'danger'
        ? 'badge-danger'
        : tone === 'info'
          ? 'badge-info'
          : '';
  return <span className={`badge ${toneClass}`.trim()}>{children}</span>;
};

/** A setting with an on/off switch, the whole row clickable. */
export const ToggleRow: React.FC<{
  label: string;
  description?: string;
  checked: boolean;
  disabled?: boolean;
  onChange: (next: boolean) => void;
}> = ({ label, description, checked, disabled = false, onChange }) => (
  <label className="toggle-row">
    <span>
      {label}
      {description && <div className="toggle-description">{description}</div>}
    </span>
    <input
      className="toggle-switch"
      type="checkbox"
      checked={checked}
      disabled={disabled}
      onChange={(e) => onChange(e.target.checked)}
    />
  </label>
);

/** Two to five choices side by side ("Off · Daily · Weekly"). */
export function SegmentedControl<T extends string>({
  value,
  options,
  disabled = false,
  onChange,
}: {
  value: T;
  options: ReadonlyArray<readonly [T, string]>;
  disabled?: boolean;
  onChange: (next: T) => void;
}) {
  return (
    <div className="segmented-control">
      {options.map(([key, label]) => (
        <button
          key={key}
          type="button"
          className="button"
          disabled={disabled}
          aria-pressed={value === key}
          onClick={() => onChange(key)}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

/** What a page shows when it has nothing yet, with the action that fills it. */
export const EmptyState: React.FC<{
  icon?: React.ReactNode;
  title: string;
  description?: string;
  actions?: React.ReactNode;
}> = ({ icon, title, description, actions }) => (
  <div className="empty-state">
    {icon}
    <div className="empty-state-title">{title}</div>
    {description && <div className="empty-state-description">{description}</div>}
    {actions && <div className="empty-actions">{actions}</div>}
  </div>
);

// ---- TruongPhoto ----

/** A missing thumbnail remains neutral; changing the URL retries a failed image. */
export const Thumb: React.FC<{
  src: string | null | undefined;
  alt: string;
  height?: number | 'auto';
  contain?: boolean;
  lazy?: boolean;
}> = ({ src, alt, height = 120, contain = false, lazy = false }) => {
  const [failedUrl, setFailedUrl] = useState<string | null>(null);
  const url = toAssetUrl(src);
  return (
    <div className={contain ? 'thumbnail thumbnail-contain' : 'thumbnail'} style={{ height }}>
      {url && failedUrl !== url ? (
        <img
          src={url}
          alt={alt}
          decoding="async"
          loading={lazy ? 'lazy' : 'eager'}
          draggable={false}
          onError={() => setFailedUrl(url)}
        />
      ) : (
        <div className="thumbnail-placeholder" role="img" aria-label={alt}>
          <ImageIcon size={22} strokeWidth={1.2} />
        </div>
      )}
    </div>
  );
};
