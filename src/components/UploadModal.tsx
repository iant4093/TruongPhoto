import React, { useCallback, useEffect, useRef, useState } from 'react';
import { UploadCloud, X } from 'lucide-react';
import { uploadSelection, type UploadReport, type TransferProgress } from '../lib/uploadSelection';
import { onProfileReset, profileGeneration } from '../lib/profileCache';
import { plural } from '../lib/format';
import { cycleDialogTab, focusDialog } from '../lib/dialogFocus';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { notifyError, notifySuccess } from '../store/feedback';
import { errorMessage, useAppStore } from '../store/useAppStore';
import { Badge } from './ui';

export interface UploadModalProps {
  open: boolean;
  initialFiles?: File[];
  onFilesAccepted?: () => void;
  onClose: () => void;
}

export const UploadModal: React.FC<UploadModalProps> = ({
  open,
  initialFiles = [],
  onFilesAccepted,
  onClose,
}) => {
  const bumpLibraryRevision = useAppStore((s) => s.bumpLibraryRevision);
  const refreshFolders = useAppStore((s) => s.refreshFolders);
  const refreshSystemInfo = useAppStore((s) => s.refreshSystemInfo);

  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const receiptAction = useRef<HTMLButtonElement>(null);
  const uploadingRef = useRef(false);
  const mountedRef = useRef(true);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const [dragOver, setDragOver] = useState(false);
  const [uploading, setUploading] = useState(false);
  const [progress, setProgress] = useState<TransferProgress>({ percent: 0, saving: false });
  const [errorLimit, setErrorLimit] = useState(20);
  const [showNames, setShowNames] = useState(false);
  const [selectedCount, setSelectedCount] = useState(0);
  const [result, setResult] = useState<UploadReport | null>(null);
  const [error, setError] = useState<string | null>(null);
  const abortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    const unsubscribe = onProfileReset(() => abortRef.current?.abort());
    return () => {
      mountedRef.current = false;
      unsubscribe();
      // StrictMode immediately mounts the same dialog a second time.
      queueMicrotask(() => {
        if (!mountedRef.current) abortRef.current?.abort();
      });
    };
  }, []);

  const runUpload = useCallback(
    async (files: File[], previous?: UploadReport) => {
      if (!files.length || uploadingRef.current) return;
      uploadingRef.current = true;
      setUploading(true);
      setProgress({ percent: 0, saving: false });
      setSelectedCount(files.length);
      setResult(null);
      setError(null);
      setErrorLimit(20);
      if (!previous) setShowNames(false);
      const generation = profileGeneration();
      const current = () => mountedRef.current && generation === profileGeneration();
      const controller = new AbortController();
      abortRef.current = controller;
      try {
        const batch = await uploadSelection(files, controller.signal, (value) => {
          if (current())
            setProgress((prev) =>
              prev.percent === value.percent && prev.saving === value.saving ? prev : value,
            );
        });
        if (!current()) return;
        const summary: UploadReport = {
          uploaded: (previous?.uploaded ?? 0) + batch.uploaded,
          errors: previous ? [...previous.errors, ...batch.errors] : batch.errors,
          unconfirmed: (previous?.unconfirmed ?? 0) + batch.unconfirmed,
          filesToCheck: previous
            ? [...previous.filesToCheck, ...batch.filesToCheck]
            : batch.filesToCheck,
          unsent: batch.unsent,
        };
        setResult(summary);
        if (batch.uploaded || batch.unconfirmed) {
          bumpLibraryRevision();
          void refreshFolders().catch(() => {});
          void refreshSystemInfo().catch(() => {});
        }
        if (controller.signal.aborted && (batch.unconfirmed || batch.unsent.length)) {
          setError('Upload cancelled.');
        } else if (batch.interruption) {
          setError(errorMessage(batch.interruption));
        } else if (batch.uploaded && !batch.errors.length && !batch.unconfirmed) {
          notifySuccess(`Uploaded ${plural(batch.uploaded, 'item')}`);
        }
      } catch (err) {
        if (!current()) return;
        setError(errorMessage(err));
        notifyError(err, 'Upload failed');
      } finally {
        abortRef.current = null;
        uploadingRef.current = false;
        if (current()) setUploading(false);
      }
    },
    [bumpLibraryRevision, refreshFolders, refreshSystemInfo],
  );

  useEffect(() => {
    if (!open) {
      setDragOver(false);
      setProgress({ percent: 0, saving: false });
      setSelectedCount(0);
      setResult(null);
      setError(null);
      return;
    }

    const restoreFocus = focusDialog(dialogRef.current);
    const layer = pushEscapeLayer();
    const onKeyDown = (event: KeyboardEvent) => {
      if (!isTopEscapeLayer(layer)) return;
      cycleDialogTab(event, dialogRef.current);
      if (event.key === 'Escape' && !uploadingRef.current) {
        event.preventDefault();
        event.stopPropagation();
        onCloseRef.current();
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('keydown', onKeyDown);
      popEscapeLayer(layer);
      restoreFocus();
    };
  }, [open]);

  useEffect(() => {
    if (open && initialFiles.length > 0) {
      void runUpload(initialFiles);
      onFilesAccepted?.();
    }
  }, [open, initialFiles, onFilesAccepted, runUpload]);

  // When the cancel button disappears, keep keyboard focus inside the
  // dialog. Do not move it away from someone reading a different control.
  useEffect(() => {
    if (open && result && !uploading && document.activeElement === document.body)
      receiptAction.current?.focus();
  }, [open, result, uploading]);

  if (!open) return null;

  return (
    <div
      className="modal-backdrop"
      onDragOver={(e) => e.preventDefault()}
      onDrop={(e) => e.preventDefault()}
      onClick={() => {
        if (!uploading) onClose();
      }}
    >
      <div
        ref={dialogRef}
        tabIndex={-1}
        className="panel upload-modal stack"
        role="dialog"
        aria-modal="true"
        aria-label="Upload media"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="row" style={{ justifyContent: 'space-between' }}>
          <strong style={{ fontSize: 15 }}>Upload Media</strong>
          <button
            type="button"
            className="icon-button"
            aria-label="Close upload modal"
            disabled={uploading}
            onClick={onClose}
          >
            <X size={16} />
          </button>
        </div>

        <div
          role="button"
          tabIndex={uploading ? -1 : 0}
          aria-disabled={uploading}
          className={`upload-dropzone${dragOver ? ' is-drag-over' : ''}`}
          hidden={uploading || !!result?.unconfirmed || !!result?.unsent.length}
          aria-label="Select or drop files to upload"
          onClick={() => {
            if (!uploading) fileInputRef.current?.click();
          }}
          onKeyDown={(e) => {
            if ((e.key === 'Enter' || e.key === ' ') && !uploading) {
              e.preventDefault();
              fileInputRef.current?.click();
            }
          }}
          onDragEnter={(e) => {
            e.preventDefault();
            e.stopPropagation();
            setDragOver(true);
          }}
          onDragOver={(e) => {
            e.preventDefault();
            e.stopPropagation();
            setDragOver(true);
          }}
          onDragLeave={(e) => {
            e.stopPropagation();
            if (e.relatedTarget instanceof Node && e.currentTarget.contains(e.relatedTarget)) {
              return;
            }
            setDragOver(false);
          }}
          onDrop={(e) => {
            e.preventDefault();
            e.stopPropagation();
            setDragOver(false);
            if (uploadingRef.current) return;
            const dropped = Array.from(e.dataTransfer.files);
            void runUpload(dropped);
          }}
        >
          <UploadCloud size={28} strokeWidth={1.4} />
          <div style={{ fontWeight: 500, color: 'var(--text-primary)' }}>
            Drop photos or videos here, or click to browse
          </div>
          <input
            ref={fileInputRef}
            type="file"
            disabled={uploading}
            onClick={(e) => e.stopPropagation()}
            multiple
            accept="image/*,video/*,.cr3,.cr2,.nef,.arw,.dng,.raf,.orf,.rw2,.heic,.heif,.jxl,.livp"
            style={{ display: 'none' }}
            onChange={(e) => {
              const files = Array.from(e.target.files ?? []);
              e.target.value = '';
              void runUpload(files);
            }}
          />
        </div>

        {uploading && (
          <div className="stack" style={{ gap: 6 }}>
            <div className="row" style={{ justifyContent: 'space-between', fontSize: 12 }}>
              <span role="status">
                {progress.saving
                  ? 'Saving to library…'
                  : `Uploading ${plural(selectedCount, 'file')}…`}
              </span>
              <span style={{ fontVariantNumeric: 'tabular-nums' }}>{progress.percent}%</span>
            </div>
            <div
              className="upload-progress-bar"
              role="progressbar"
              aria-label="Upload progress"
              aria-valuenow={progress.percent}
              aria-valuemin={0}
              aria-valuemax={100}
            >
              <div style={{ width: `${progress.percent}%` }} />
            </div>
          </div>
        )}

        {error || result?.unconfirmed ? (
          <div className="error-banner" role="alert" style={{ marginBottom: 0 }}>
            {error}
            {result?.unconfirmed
              ? ` Check your library for ${plural(result.unconfirmed, 'unconfirmed file')} before uploading again.`
              : ''}
          </div>
        ) : null}

        {result && (
          <div className="stack" style={{ gap: 8 }}>
            <div className="row" style={{ flexWrap: 'wrap', gap: 8 }} role="status">
              <Badge tone={result.uploaded ? 'ok' : 'muted'}>{result.uploaded} succeeded</Badge>
              {result.errors.length > 0 && (
                <Badge tone="danger">{result.errors.length} failed</Badge>
              )}
              {result.unsent.length > 0 && <Badge>{result.unsent.length} not sent</Badge>}
            </div>
            {result.filesToCheck.length > 0 && (
              <div className="upload-check stack">
                <button
                  type="button"
                  className="button"
                  aria-expanded={showNames}
                  onClick={() => setShowNames((v) => !v)}
                >
                  {showNames ? 'Hide file names' : 'Show files to check'} (
                  {result.filesToCheck.length.toLocaleString()})
                </button>
                {showNames && (
                  <>
                    {result.filesToCheck.length > result.unconfirmed && (
                      <span>
                        The library confirmed some files without identifying each one. Check all
                        names in the affected batches.
                      </span>
                    )}
                    <textarea
                      readOnly
                      aria-label="Files to check in your library"
                      rows={Math.min(5, result.filesToCheck.length)}
                      value={result.filesToCheck.join('\n')}
                    />
                  </>
                )}
              </div>
            )}
            {result.errors.length > 0 && (
              <div className="upload-errors stack">
                {result.errors.slice(0, errorLimit).map((item, idx) => (
                  <div key={idx} className="upload-error-item">
                    <strong>{item.filename}</strong>
                    <span>{item.message}</span>
                  </div>
                ))}
                {result.errors.length > errorLimit && (
                  <button
                    type="button"
                    className="button"
                    onClick={() => setErrorLimit((limit) => limit + 20)}
                  >
                    Show more errors ({result.errors.length - errorLimit} left)
                  </button>
                )}
              </div>
            )}
            {result.unsent.length > 0 && (
              <button
                className="button button-primary"
                type="button"
                ref={receiptAction}
                onClick={() => void runUpload(result.unsent, result)}
              >
                Continue with {plural(result.unsent.length, 'unsent file')}
              </button>
            )}
          </div>
        )}

        <div className="confirm-actions" style={{ marginTop: 4 }}>
          {uploading && (
            <button type="button" className="button" onClick={() => abortRef.current?.abort()}>
              Cancel upload
            </button>
          )}
          <button
            type="button"
            className="button"
            disabled={uploading}
            ref={result?.unsent.length ? undefined : receiptAction}
            onClick={onClose}
          >
            {result ? 'Done' : 'Close'}
          </button>
        </div>
      </div>
    </div>
  );
};
