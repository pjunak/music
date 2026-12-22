/** Match the server's cue lookup for legacy duplicate names within one mode. */
export function playlistsByName<T extends { id: number; name: string }>(playlists: T[]): T[] {
  const named = new Map<string, T>();
  for (const playlist of playlists) {
    const current = named.get(playlist.name);
    if (!current || playlist.id < current.id) named.set(playlist.name, playlist);
  }
  return Array.from(named.values());
}
