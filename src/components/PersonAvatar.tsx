import React, { useState } from 'react';
import { User } from 'lucide-react';
import { faceThumbUrl } from '../lib/api';
import type { PersonSummary } from '../types/api';

export const PersonAvatar: React.FC<{
  person: PersonSummary;
  size?: number;
}> = ({ person, size = 84 }) => {
  const [failedFaceId, setFailedFaceId] = useState<string | null>(null);
  const faceId = person.cover_face_id;
  const showImage = Boolean(faceId && failedFaceId !== faceId);

  return (
    <span className="person-avatar" style={{ width: size, height: size }}>
      {showImage ? (
        <img
          src={faceThumbUrl(faceId!)}
          alt={person.name || 'Unnamed'}
          loading="lazy"
          decoding="async"
          onError={() => setFailedFaceId(faceId)}
        />
      ) : (
        <User size={Math.round(size * 0.36)} strokeWidth={1.3} aria-hidden="true" />
      )}
    </span>
  );
};
