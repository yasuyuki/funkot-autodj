const outro = v => (v.act === 1 ? 2 : 4);
export const state = v => {
  if (v.finished && !v.frozen) return 'Playback finished';
  if (v.began !== 'ok') return 'Crossfade off the bar line';
  const edit = v.frozen ? ', queue frozen by an edit' : '';
  if (v.act === 0) return `Nothing playing${edit}`;
  if (v.fade > 0) return 'Crossfade';
  if (v.pos < outro(v)) return `Main part${edit}`;
  if (v.stage !== 'full') return 'Outro, track still being prepared';
  if (v.frozen) return 'Outro, queue frozen by an edit';
  return v.wait ? 'Outro, waiting to hand off' : 'Outro reached';
};
export const step = (action, from, to) => ({
  Deliver: 'the next track arrives',
  GrowNext: 'more of the next track arrives',
  GrowActive: 'the rest of the track arrives',
  Exhaust: 'the queue runs out',
  FadeAtOutro: to.began === 'ok' ? 'the next track is ready' : 'the next track was ready before the rest of this one arrived',
  FadeAfterWait: 'a bar line comes with two bars or more left',
  FirstStarts: 'a track is ready',
  Plays: state(from) === state(to) ? 'the track plays on' : from.fade > 0 ? 'the crossfade ends' : !from.wait && to.wait ? 'the next track is not ready' : 'the outro starts',
  PreviewRunsOut: 'the crossfade ends',
  SoloAfterEnd: 'the track ends and the next one starts alone',
  SilenceAfterEnd: 'the track ends with nothing ready',
  Finishes: 'the last track ends',
  Freeze: 'you edit the queue',
  EditCancelled: 'the edit is saved or dropped',
  EditSaved: 'the edit is saved or dropped',
  Done: null,
})[action] ?? action;
export const group = v => (v.began !== 'ok' ? 'wrong' : v.frozen ? 'frozen' : 'normal');
export const colors = { normal: 'blue', frozen: 'purple', wrong: 'orange' };
export const title = 'Automatic hand-off';
