export const state = v => {
  if (v.phase === 'computing') return 'Being computed for this pair';
  if (v.phase === 'ready') return 'Ready for this pair';
  return v.fade > 0 ? 'Not started during a crossfade' : v.act !== 0 && v.nxt !== 'none' ? 'Pair known' : 'No pair to align';
};
export const step = (action, from, to) => ({
  Deliver: 'the next track arrives',
  GrowNext: 'more of either track arrives',
  GrowActive: 'more of either track arrives',
  Exhaust: null,
  PhaseKick: 'the worker starts',
  PhaseReply: 'the worker answers',
  FadeAtOutro: 'the crossfade starts',
  FadeAfterWait: 'the crossfade starts',
  FirstStarts: 'the next track starts alone',
  SoloAfterEnd: 'the next track starts alone',
  Plays: from.fade > 0 ? 'the crossfade ends' : 'the track plays on',
  PreviewRunsOut: 'the crossfade ends',
  Done: null,
})[action] ?? action;
export const title = 'Beat alignment of the next hand-off';
