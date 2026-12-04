import React from 'react';
import { ScanSearch, Trash2 } from 'lucide-react';

/** The viewer's "⋯" menu: less common photo actions (Find similar, Move to Trash). */
export const LightboxActionsMenu: React.FC<{
  canMutate: boolean;
  trashing: boolean;
  onClose: () => void;
  onFindSimilar: () => void;
  onTrash: () => void;
}> = ({ canMutate, trashing, onClose, onFindSimilar, onTrash }) => (
  <div className="lightbox-menu" role="menu" aria-label="More photo actions">
    <button
      type="button"
      role="menuitem"
      onClick={() => {
        onClose();
        onFindSimilar();
      }}
    >
      <ScanSearch size={15} />
      <span>Find similar photos</span>
    </button>
    {canMutate && (
      <button
        type="button"
        role="menuitem"
        className="is-danger"
        disabled={trashing}
        onClick={() => {
          onClose();
          onTrash();
        }}
      >
        <Trash2 size={15} />
        <span>Move to Trash</span>
      </button>
    )}
  </div>
);
