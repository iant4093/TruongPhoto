import { describe, expect, it } from 'vitest';
import { sharedAlbumTokenFromPath } from '../src/components/views/PublicAlbumView';

describe('sharedAlbumTokenFromPath', () => {
  const token = 'DHwjWPBVRANKug75t1AsGetqQFJ8T8is4JPwYXwO70I';

  it('recognises share-link paths', () => {
    expect(sharedAlbumTokenFromPath(`/s/${token}`)).toBe(token);
    expect(sharedAlbumTokenFromPath(`/s/${token}/`)).toBe(token);
  });

  it('ignores every other page and malformed tokens', () => {
    expect(sharedAlbumTokenFromPath('/')).toBeNull();
    expect(sharedAlbumTokenFromPath('/timeline')).toBeNull();
    expect(sharedAlbumTokenFromPath(`/s/${token.slice(1)}`)).toBeNull();
    expect(sharedAlbumTokenFromPath(`/s/${token}x`)).toBeNull();
    expect(sharedAlbumTokenFromPath('/s/../../api/assets')).toBeNull();
  });
});
