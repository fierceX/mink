import { describe, it, expect } from 'vitest';
import { emptySession, type GoalSnapshot } from './types';
import { reduceWorkbench, projectMessages, mergeTodo, applyGoalRead } from './workbenchReducer';
import { conversationToEvents } from './toolFormat';
import { projectTurns } from './transcriptProjection';
const snapshot = (rows: Record<string,unknown>[] = []) => reduceWorkbench(emptySession('s','s'), {type:'session_snapshot',generation:'g',stream_sequence:0,conversation:rows,progress:[],running:true,current_turn:'t',phase:'running',inputs:[],capabilities:{image_input:{kind:'unsupported'}}});
describe('workbench authority and projection',()=>{
  it('reconnects while running and replaces transient response by formal identity',()=>{
    let state=snapshot([{seq:1,role:'user',content:'task',_mink:{input_id:'task',turn_id:'t'}}]);
    expect(state.desynced).toBe(false); expect(state.running).toBe(true);
    state=reduceWorkbench(state,{type:'text',content:'draft response',stream_sequence:1,generation:'g'});
    state=reduceWorkbench(state,{type:'conversation_committed',conversation_seq:2,message:{role:'assistant',content:[{type:'text',text:'accepted response'}]},generation:'g',stream_sequence:2});
    expect(state.items.filter(item=>item.kind==='text')).toEqual([{kind:'text',key:'message:2:0',text:'accepted response'}]);
    expect(reduceWorkbench(state,{type:'text',content:'old',generation:'old',stream_sequence:99})).toBe(state);
    expect(reduceWorkbench(state,{type:'text',content:'duplicate',generation:'g',stream_sequence:2})).toBe(state);
  });
  it('internal messages do not create turns; guidance stays in its original turn',()=>{
    const rows=[{seq:1,role:'user',content:'task'}, {seq:2,role:'user',internal:true,content:'checkpoint'}, {seq:3,role:'user',content:'guidance',_mink:{input_id:'guide',guidance:true}}, {seq:4,role:'assistant',content:[{type:'text',text:'final'}]}];
    const state=projectMessages(emptySession('s','s'),rows); const turns=projectTurns(state.items);
    expect(turns).toHaveLength(1); expect(turns[0].segments.at(-1)?.kind).toBe('message');
    expect(state.items.find(item=>item.key==='input:guide')).toMatchObject({kind:'user',guidance:true});
  });
  it('history retains structured result metadata and >100 blocks cannot collide',()=>{
    const events=conversationToEvents({seq:5,role:'assistant',content:Array.from({length:150},(_,index)=>({type:'tool_use',id:String(index),name:'Read',input:{path:'src.rs'}}))});
    expect(new Set(events.map(event=>event.key)).size).toBe(150);
    const result=conversationToEvents({seq:6,role:'user',content:[{type:'tool_result',tool_use_id:'1',content:'out',_mink:{status:{state:'failed',kind:'timeout'},presentation:{kind:'plan',data:{content:'plan'}},artifacts:[{id:'a'}]}}]});
    expect(result[0]).toMatchObject({status:{state:'failed'},artifacts:[{id:'a'}],presentation:{kind:'plan'}});
  });
  it('retains chronology of retry and signal evidence across formal commits',()=>{
    let state=snapshot([{seq:1,role:'user',content:'task'}]);
    state=reduceWorkbench(state,{type:'retry',after_conversation_seq:1,generation:'g',stream_sequence:1});
    state=reduceWorkbench(state,{type:'conversation_committed',conversation_seq:2,message:{role:'assistant',content:[{type:'text',text:'accepted'}]},generation:'g',stream_sequence:2});
    expect(state.items.map(item=>item.kind)).toEqual(['user','system','text']);
    const turn=projectTurns(state.items)[0]; expect(turn.segments[0].kind).toBe('message');
  });
  it('a delayed pending receipt cannot duplicate an already committed input',()=>{
    let state=snapshot([{seq:1,role:'user',content:'guide',_mink:{input_id:'g'}}]);
    state=reduceWorkbench(state,{type:'inputs_updated',inputs:[{input_id:'g',status:'pending'}],generation:'g',stream_sequence:1});
    expect(state.inputs![0].status).toBe('applied');
  });
  it('todo deltas preserve completed items and apply explicit removals',()=>{
    const previous={revision:2,items:[{id:'done',content:'completed',status:'completed'},{id:'active',content:'work',status:'in_progress'}]};
    const next=mergeTodo(previous,{revision:3,items:[],changes:[{change:'completed',id:'active'}]});
    expect(next.items).toHaveLength(2); expect(next.items![1].status).toBe('completed');
    expect(mergeTodo(next,{revision:4,items:[],changes:[{change:'removed',id:'done'}]}).items).toHaveLength(1);
    expect(mergeTodo(next,{revision:2,items:[]})).toBe(next);
  });

  it('snapshot replaces transport deduplication so repeated progress survives gap recovery',()=>{
    let state=snapshot([{seq:1,role:'user',content:'task'}]);
    const progress={type:'text',content:'still generating',generation:'g',stream_sequence:1,turn_id:'t',sequence:2};
    state=reduceWorkbench(state,progress);
    state=reduceWorkbench(state,{type:'session_snapshot',generation:'g',stream_sequence:1,conversation:[{seq:1,role:'user',content:'task'}],progress:[progress],inputs:[],current_turn:'t',phase:'running',running:true});
    expect(state.items.at(-1)).toMatchObject({kind:'text',text:'still generating'});
    expect(state.desynced).toBe(false);
  });

  it('different runtime generations never reuse transient reading identities',()=>{
    const left=reduceWorkbench(snapshot(),{type:'thinking',content:'left',generation:'g',stream_sequence:1});
    const right=reduceWorkbench(reduceWorkbench(emptySession('s','s'),{type:'session_snapshot',generation:'new',stream_sequence:0,conversation:[],progress:[],inputs:[],running:true}),{type:'thinking',content:'right',generation:'new',stream_sequence:1});
    expect(left.items[0].key).not.toBe(right.items[0].key);
  });

  it('round usage is taken only from authoritative final outcomes and survives snapshot',()=>{
    const final={type:'turn_final',turn_id:'t',generation:'g',stream_sequence:1,outcome:{turn_id:'t',usage:{request_count:1,reported_request_count:0,unreported_request_count:1,tokens:{input_tokens:0,output_tokens:0}}}};
    const state=reduceWorkbench(snapshot(),final);expect(state.outcomes?.t.usage).toEqual(final.outcome.usage);
    const restored=reduceWorkbench(emptySession('s','s'),{type:'session_snapshot',generation:'g',stream_sequence:1,conversation:[],progress:[],inputs:[],running:false,last_final:final});
    expect(restored.outcomes?.t.usage).toEqual(final.outcome.usage);
  });

});

describe('REST goal reads',()=>{
  const goal=(id:string,revision:number):GoalSnapshot=>({id,revision,status:'paused',phase:'idle'});
  it('takes a newer revision of the same goal and ignores an older answer',()=>{
    const current={...snapshot(),goal:goal('g1',4)};
    expect(applyGoalRead(current,goal('g1',5),current.lastSeq).goal?.revision).toBe(5);
    expect(applyGoalRead(current,goal('g1',4),current.lastSeq)).toBe(current);
    expect(applyGoalRead(current,goal('g1',3),current.lastSeq)).toBe(current);
  });
  it('accepts a replacement or a clear only while no stream event advanced',()=>{
    const current={...snapshot(),goal:goal('g1',4)};
    expect(applyGoalRead(current,goal('g2',1),current.lastSeq).goal?.id).toBe('g2');
    const advanced={...current,lastSeq:current.lastSeq+1};
    expect(applyGoalRead(advanced,goal('g2',1),current.lastSeq)).toBe(advanced);
    expect(applyGoalRead(advanced,null,current.lastSeq)).toBe(advanced);
    expect(applyGoalRead(current,null,current.lastSeq).goal).toBeNull();
  });
  it('never resurrects a cleared goal from a hidden snapshot',()=>{
    const current={...snapshot(),goal:null};
    expect(applyGoalRead(current,{...goal('g1',1),hidden:true},current.lastSeq)).toBe(current);
  });

  it('incremental sequential conversation_committed matches full projectMessages replay', () => {
    const userRow = { seq: 1, role: 'user', content: 'run read', _mink: { input_id: 'u1', turn_id: 't1' } };
    const assistantCall = { seq: 2, role: 'assistant', content: [{ type: 'tool_use', id: 'tc1', name: 'Read', input: { path: 'a.ts' } }] };
    const toolResult = { seq: 3, role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tc1', content: 'hello' }] };
    const assistantFinal = { seq: 4, role: 'assistant', content: [{ type: 'text', text: 'done' }] };

    let inc = snapshot([userRow]);
    inc = reduceWorkbench(inc, { type: 'text', content: 'partial live', stream_sequence: 1, generation: 'g' });
    inc = reduceWorkbench(inc, { type: 'conversation_committed', conversation_seq: 2, message: assistantCall, generation: 'g', stream_sequence: 2 });
    inc = reduceWorkbench(inc, { type: 'conversation_committed', conversation_seq: 3, message: toolResult, generation: 'g', stream_sequence: 3 });
    inc = reduceWorkbench(inc, { type: 'conversation_committed', conversation_seq: 4, message: assistantFinal, generation: 'g', stream_sequence: 4 });

    const replayed = projectMessages(snapshot(), [userRow, assistantCall, toolResult, assistantFinal]);
    expect(inc.items).toEqual(replayed.items);
  });
});

describe('context projections', () => {
  const frame = (over: Record<string, unknown> = {}) => ({
    type: 'context_projection', trigger: 'model_tool', outcome: 'committed',
    view_generation: 2, before_tokens: 90000, after_tokens: 30000,
    after_conversation_seq: 1, generation: 'g', stream_sequence: 5, ...over,
  });

  it('places the divider after the committed rows and before in-flight output', () => {
    let state = snapshot([{ seq: 1, role: 'user', content: 'task' }]);
    state = reduceWorkbench(state, { type: 'text', content: 'streaming', generation: 'g', stream_sequence: 4 });
    state = reduceWorkbench(state, frame());
    expect(state.items.map(item => item.kind)).toEqual(['user', 'projection', 'text']);
    expect(state.projections).toHaveLength(1);
    expect(state.items[1]).toMatchObject({ kind: 'projection', viewGeneration: 2, afterConversationSeq: 1 });
  });

  it('keeps one divider per projection across a rebuild and a duplicate frame', () => {
    let state = snapshot([{ seq: 1, role: 'user', content: 'task' }]);
    state = reduceWorkbench(state, frame());
    state = reduceWorkbench(state, frame({ stream_sequence: 6 }));
    state = reduceWorkbench(state, { type: 'conversation_committed', conversation_seq: 2, message: { role: 'assistant', content: [{ type: 'text', text: 'done' }] }, generation: 'g', stream_sequence: 7 });
    expect(state.projections).toHaveLength(1);
    expect(state.items.filter(item => item.kind === 'projection')).toHaveLength(1);
    const replayed = projectMessages(state, state.messages ?? []);
    expect(replayed.items.map(item => item.kind)).toEqual(['user', 'projection', 'text']);
  });

  it('positions a replayed projection by its conversation seq', () => {
    const rows = [
      { seq: 1, role: 'user', content: 'a' },
      { seq: 2, role: 'assistant', content: [{ type: 'text', text: 'b' }] },
      { seq: 3, role: 'user', content: 'c' },
    ];
    const state = projectMessages({
      ...emptySession('s', 's'),
      projections: [{ id: 'x', viewGeneration: 1, trigger: 'auto_threshold', beforeTokens: 10, afterTokens: 5, omittedRanges: [], afterConversationSeq: 2 }],
    }, rows);
    expect(state.items.map(item => item.kind)).toEqual(['user', 'text', 'projection', 'user']);
  });

  it('ignores a projection that did not commit', () => {
    const state = reduceWorkbench(snapshot([{ seq: 1, role: 'user', content: 'task' }]), frame({ outcome: 'unchanged' }));
    expect(state.projections).toHaveLength(0);
    expect(state.items.some(item => item.kind === 'projection')).toBe(false);
  });

  it('prunes stale projections across snapshot generation changes', () => {
    let state = snapshot([{ seq: 1, role: 'user', content: 'task' }]);
    state = reduceWorkbench(state, frame());
    expect(state.projections).toHaveLength(1);
    const nextSnapshot = reduceWorkbench(state, {
      type: 'session_snapshot',
      generation: 'g2',
      stream_sequence: 1,
      running: false,
      phase: 'idle',
      conversation: [{ seq: 1, role: 'user', content: 'task' }],
      progress: [],
      inputs: [],
      resources: { plan: { plan: null, draft: null }, todo: { revision: 0, items: [] }, artifacts: [] },
    });
    expect(nextSnapshot.projections).toHaveLength(0);
    expect(nextSnapshot.items.some(item => item.kind === 'projection')).toBe(false);
  });

  it('hides pre-window projection dividers until older rows are loaded', () => {
    let state = snapshot([
      { seq: 3, role: 'user', content: 'older' },
      { seq: 4, role: 'assistant', content: [{ type: 'text', text: 'old reply' }] },
      { seq: 10, role: 'user', content: 'recent' },
    ]);
    state = reduceWorkbench(state, frame({ after_conversation_seq: 3 }));
    expect(state.projections).toHaveLength(1);

    const truncated = reduceWorkbench(state, {
      type: 'session_snapshot',
      generation: 'g',
      stream_sequence: 10,
      running: false,
      phase: 'idle',
      conversation: [{ seq: 10, role: 'user', content: 'recent' }],
      progress: [],
      inputs: [],
      resources: { plan: { plan: null, draft: null }, todo: { revision: 0, items: [] }, artifacts: [] },
    });
    expect(truncated.projections).toHaveLength(1);
    expect(truncated.items.some(item => item.kind === 'projection')).toBe(false);

    const expanded = projectMessages(truncated, [
      { seq: 3, role: 'user', content: 'older' },
      { seq: 4, role: 'assistant', content: [{ type: 'text', text: 'old reply' }] },
      { seq: 10, role: 'user', content: 'recent' },
    ]);
    expect(expanded.items.map(item => item.kind)).toEqual(['user', 'projection', 'text', 'user']);
  });

  it('hydrates projection dividers from session_snapshot.projections across reconnects and generation changes', () => {
    const fresh = reduceWorkbench(emptySession('s', 's'), {
      type: 'session_snapshot',
      generation: 'g-reopened',
      stream_sequence: 12,
      running: false,
      phase: 'idle',
      conversation: [
        { seq: 1, role: 'user', content: 'task' },
        { seq: 2, role: 'assistant', content: [{ type: 'text', text: 'reply' }] },
      ],
      projections: [
        {
          type: 'context_projection',
          trigger: 'model_tool',
          outcome: 'committed',
          view_generation: 2,
          before_tokens: 90000,
          after_tokens: 30000,
          after_conversation_seq: 1,
        },
        {
          type: 'context_projection',
          trigger: 'model_tool',
          outcome: 'committed',
          view_generation: 2,
          before_tokens: 90000,
          after_tokens: 30000,
          after_conversation_seq: 1,
        },
      ],
      progress: [],
      inputs: [],
      resources: { plan: { plan: null, draft: null }, todo: { revision: 0, items: [] }, artifacts: [] },
    });
    expect(fresh.projections).toHaveLength(1);
    expect(fresh.items.map(item => item.kind)).toEqual(['user', 'projection', 'text']);
  });
});
