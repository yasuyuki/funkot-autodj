export const state = v => {
  if (v.dropped) return 'A prepared track is lost';
  if (v.active === 0) return v.loader === 'done' && v.next === 0 && v.mail === 0 ? 'Every track played' : 'Nothing playing';
  const next = v.next !== 0 ? 'next ready' : 'next not ready';
  if (v.prev !== 0) return `Crossfade, ${v.last !== 0 ? 'previous kept, ' : ''}${next}`;
  return `One track, ${v.last !== 0 ? 'previous kept, ' : ''}${next}`;
};
export const step = (action, from, to) => ({
  LoaderTakesPermit: to.loader === 'done' ? 'the queue runs out' : 'the loader takes a slot',
  LoaderSendsTrack: 'the loader finishes a track',
  EngineReceives: 'a prepared track arrives',
  SoloStart: 'a prepared track starts',
  AutoFade: 'the outro starts',
  FadeEnds: 'the crossfade ends',
  TrackEnds: 'the track ends',
  YouFadeToNext: 'you skip',
  YouFadeToPrevious: 'you go back with a crossfade',
  YouRestart: 'you restart the track',
  YouJumpToNext: 'you jump to the next intro',
  YouJumpToPrevious: 'you jump to the previous intro',
  Revoke: 'the host takes the next track back',
  ReplaceQueue: 'the host replaces the queue',
  Ended: null,
})[action] ?? action;
export const group = v => (v.dropped ? 'lost' : v.prev !== 0 ? 'fade' : v.active !== 0 ? 'one' : 'edge');
export const colors = { lost: 'orange', fade: 'purple', one: 'blue', edge: 'tan' };
export const title = 'Prepared tracks held by the engine';
