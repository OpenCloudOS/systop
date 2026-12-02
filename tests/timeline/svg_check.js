const assert = require('assert');
const fs = require('fs');
const vm = require('vm');

const path = process.argv[2] || 'tools/timeline-preview.svg';
const live = process.argv.includes('--live');
const svg = fs.readFileSync(path, 'utf8');
const data = JSON.parse(/id="timeline-data"[^>]*><!\[CDATA\[([\s\S]*?)\]\]><\/script>/.exec(svg)[1]);
const script = /<script type="text\/ecmascript"><!\[CDATA\[([\s\S]*?)\]\]><\/script>/.exec(svg)[1];
assert.strictEqual((svg.match(/<svg /g) || []).length, 1);
assert(!/\b(?:href|src)=/.test(svg));
if (!data.sparse) assert(data.lanes.length >= (live ? 1 : 2));
const elements = {}, handlers = {}, timers = [];
function element() {
    return {style:{},children:[],setAttribute(key,value){this[key]=value;},appendChild(child){this.children.push(child);},replaceChildren(){this.children=[];}};
}
for (const id of ['timeline-data','selection','summary','stack-panel','flame-panel','stack-lines','stack-heading','cpu-flame','zoom']) elements[id]=element();
elements['timeline-data'].textContent=JSON.stringify(data);
elements.zoom.textContent=/id="zoom"[^>]*>([^<]*)</.exec(svg)[1];
const tracks=Array.from({length:Math.max(data.lanes.length,1)},element), ticks=Array.from({length:Math.max(data.lanes.length,1)*6},element);
const resetOf=index=>({target:{closest:selector=>selector==='.zoom-reset'?{dataset:{lane:String(index)}}:null}});
const others=index=>tracks.filter((_,other)=>other!==index);
assert.strictEqual((svg.match(/class="zoom-reset"/g) || []).length,data.lanes.length,'one Reset per lane');
assert.strictEqual((svg.match(/class="tick"/g) || []).length,data.lanes.length*6,'one 6-tick time axis per lane');
const root = {
    namespaceURI:'http://www.w3.org/2000/svg',captures:0,releases:0,
    createSVGPoint(){return {matrixTransform(){return {x:this.x*2,y:this.y*2};}};},
    getScreenCTM(){return {inverse(){return {};}};},
    querySelectorAll(selector){return selector==='.track'?tracks:selector==='.tick'?ticks:[];},
    setPointerCapture(){this.captures++;},releasePointerCapture(){this.releases++;},
    addEventListener(name,callback){handlers[name]=callback;}
};
vm.runInNewContext(script,{
    document:{documentElement:root,getElementById:id=>elements[id],createElementNS:element},
    setTimeout:callback=>timers.push(callback)
});
if (data.sparse) {
    assert(!data.events && !data.stacks && !data.stack_keys && !data.stack_details,'sparse payload has one Frame stack table only');
    assert(!/class="event"/.test(svg),'sparse waits have no boundary paths');
    assert.strictEqual((svg.match(/class="span"/g) || []).length,data.lanes.reduce((count,lane)=>count+lane.spans.length,0));
    for (let lane=0;lane<data.lanes.length;lane++) {
        assert.strictEqual(data.sparse.waits[lane].length,data.lanes[lane].spans.length);
        assert(data.lanes[lane].spans.every(span=>['Sleep','Uninterruptible','Runnable'].includes(span.state)));
        assert(data.sparse.samples[lane].every((sample,index,list)=>index===0 || list[index-1].time<=sample.time));
    }
    if (!data.lanes.length) {console.log(`PASS ${path}: empty sparse result, no fabricated Running`); process.exit(0);}
    const lane=data.lanes.findIndex(item=>item.spans.length) >= 0 ? data.lanes.findIndex(item=>item.spans.length) : 0;
    function sparseEvent(time,span) {
        const group={dataset:{lane:String(lane)}};
        const target={dataset:{span:String(span ?? 0)},closest:()=>group};
        const kind=span===undefined?'.lane-range':'.span';
        return {clientX:(190+time/data.to*990)/2,clientY:60,pointerId:7,target:{closest:selector=>selector===kind?target:selector==='.lane'?group:null}};
    }
    const reset=resetOf(lane);
    const full=`×1.0 · ${Math.round(data.to)} ns window`;
    const flush=()=>{while(timers.length)timers.shift()();};
    if (data.lanes[lane].spans.length) {
        const span=data.lanes[lane].spans[0], wait=data.sparse.waits[lane][0];
        handlers.pointerdown(sparseEvent(span.start,0)); handlers.pointerup(sparseEvent(span.start,0));
        assert.strictEqual(root.captures,0,'wait tap must not capture the pointer: browsers retarget the click to the root');
        handlers.click(sparseEvent(span.start,0));
        assert.strictEqual(elements['flame-panel'].style.display,'none','wait tap opens entry details, not PMU flame');
        assert(elements['stack-lines'].children.some(line=>line.textContent.includes(wait.entry_ns)),'details preserve true historical entry time');
        assert(elements['stack-lines'].children.some(line=>line.textContent.includes(`kernel=${wait.kernel_result}`)));
        if (span.stack !== null) for (const context of new Set(data.frames[span.stack].map(frame=>frame.context)))
            assert(elements['stack-lines'].children.some(line=>line.textContent.startsWith(`[${context}]`)),`wait tap lists ${context} entry frames`);
    }
    function select(a,b) {
        handlers.pointerdown(sparseEvent(a)); handlers.pointermove(sparseEvent(b)); handlers.pointerup(sparseEvent(b)); flush();
    }
    select(0,data.to);
    const count=data.sparse.samples[lane].length;
    if (count) assert(elements['cpu-flame'].children[0].children[0].textContent.includes(`(${count} PMU samples, 100.00%)`));
    else assert(elements['cpu-flame'].children[0].textContent.includes('No PMU samples'));
    assert.strictEqual(elements['stack-panel'].style.display,'none');
    const prior=elements.summary.textContent;
    handlers.pointerdown(sparseEvent(data.to*0.2)); handlers.pointermove(sparseEvent(data.to*0.8)); handlers.pointercancel();
    assert.strictEqual(elements.summary.textContent,prior,'cancel restores sparse selection');
    const fixture=JSON.parse(JSON.stringify(data));
    fixture.frames=[
        [{context:'user',name:'same',module:'/a.so',address:'0x100',ip:'0x101',offset:'0x1'}],
        [{context:'user',name:'same',module:'/a.so',address:'0x100',ip:'0x102',offset:'0x2'}],
        [{context:'user',name:'same',module:'/b.so',address:'0x100',ip:'0x101',offset:'0x1'}],
    ];
    fixture.sparse.samples[lane]=[
        {time:data.to*0.1,stack:0,cpu:0},{time:data.to*0.2,stack:1,cpu:0},
        {time:data.to*0.5,stack:2,cpu:0},{time:data.to*0.8,stack:2,cpu:0},
    ];
    elements['timeline-data'].textContent=JSON.stringify(fixture);
    vm.runInNewContext(script,{document:{documentElement:root,getElementById:id=>elements[id],createElementNS:element},setTimeout:callback=>timers.push(callback)});
    select(data.to*0.1,data.to*0.8);
    assert(elements['cpu-flame'].children[0].children[0].textContent.includes('(3 PMU samples, 100.00%)'),'binary selection includes from and excludes to');
    assert.strictEqual(elements['cpu-flame'].children.length,3,'same function offsets merge; distinct modules remain separate');
    if (data.to > 1000) assert.notStrictEqual(elements.zoom.textContent,full,'lane drag zooms to the selection');
    assert(others(lane).every(track=>track.transform===undefined),'drag zooms only the dragged lane');
    handlers.click(reset);
    assert.strictEqual(elements.zoom.textContent,full,'Reset restores the full window');
    assert.strictEqual(tracks[lane].transform,'translate(190 0) scale(1 1) translate(-190 0)');
    select(data.to*0.9,data.to);
    assert(elements['cpu-flame'].children[0].textContent.includes('No PMU samples'),'empty PMU selection is valid');
    handlers.click(reset);
    handlers.pointerdown(sparseEvent(data.to*0.5)); handlers.pointerup(sparseEvent(data.to*0.5));
    assert.strictEqual(elements.zoom.textContent,full,'lane tap does not zoom');
    handlers.click(sparseEvent(data.to*0.5));
    assert(elements['cpu-flame'].children[0].children[0].textContent.includes('(4 PMU samples, 100.00%)'),'lane tap shows the visible-range flame');
    console.log(`PASS ${path}: sparse waits, single Frame payload, lane drag zoom, Reset, binary time bounds, lazy flame, details and cancellation`);
    process.exit(0);
}
const lane=data.lanes.findIndex(item=>item.spans.some(span=>span.state==='Running') && item.spans.some(span=>span.state==='Sleep'));
assert(lane>=0,'data needs a lane with Running and S');
const spans=data.lanes[lane].spans;
const runIds=spans.map((span,id)=>span.state==='Running'?id:-1).filter(id=>id>=0);
const sampled=runIds.filter(id=>data.events.some(event=>event.kind===0 && event.lane===lane && event.time>=spans[id].start && event.time<spans[id].end));
const running=(sampled.length?sampled:runIds).reduce((best,id)=>spans[id].end-spans[id].start>spans[best].end-spans[best].start?id:best);
const dragStart=live?Math.min(spans[running].start,data.to*0.5):spans[running].start;
const dragEnd=live?Math.min(data.to,dragStart+data.to*0.2):Math.min(data.to,Math.max(spans[running].end,spans[running].start+data.to*0.01));
const sleep=spans.findIndex(span=>span.state==='Sleep');
const d=spans.findIndex(span=>span.state==='Uninterruptible');
if (!live) assert(d>=0,'fixture needs D');
const blocked=d>=0?d:sleep;
function event(spanId,time) {
    const group={dataset:{lane:String(lane)}};
    const rect={dataset:{span:String(spanId)},closest:()=>group};
    return {clientX:(190+time/data.to*990)/2,clientY:60,pointerId:7,target:{closest:selector=>selector==='.span'?rect:selector==='.lane'?group:null}};
}
const reset=resetOf(lane);
const full=`×1.0 · ${Math.round(data.to)} ns window`;
const identity='translate(190 0) scale(1 1) translate(-190 0)';
function flush(){while(timers.length)timers.shift()();}
function dragLane(a,b) {
    handlers.pointerdown(event(sleep,a)); handlers.pointermove(event(sleep,b)); handlers.pointerup(event(sleep,b)); flush();
}
handlers.pointerdown(event(sleep,spans[sleep].start));
handlers.pointerup(event(sleep,spans[sleep].start));
assert.strictEqual(root.captures,0,'tap must not capture the pointer: browsers retarget the click to the root'); assert.strictEqual(root.releases,0);
assert.strictEqual(elements.zoom.textContent,full,'tap does not zoom');
handlers.click(event(sleep,spans[sleep].start));
assert.strictEqual(elements['stack-heading'].textContent,'S · entry stack');
assert.strictEqual(elements['flame-panel'].style.display,'none');
handlers.click(event(blocked,spans[blocked].start));
assert.strictEqual(elements['stack-heading'].textContent,`${d>=0?'D':'S'} · entry stack`);
const prior=elements.summary.textContent;
handlers.click(event(running,(spans[running].start+spans[running].end)/2));
assert.strictEqual(elements['stack-panel'].style.display,'none','Running click hides the entry stack');
assert.strictEqual(elements['flame-panel'].style.display,'','Running click opens the flame');
const expected=data.events.filter(event=>event.kind===0 && event.lane===lane && event.time>=spans[running].start && event.time<spans[running].end).length;
function checkFlame(count) {
    if (count) {
        const title=elements['cpu-flame'].children[0].children[0].textContent;
        assert(title.includes(`(${count} PMU samples, 100.00%)`),'flame must count PMU only on selected TID/time');
        if (!live) assert(elements['cpu-flame'].children.some(group=>group.children[0].textContent.includes('worker_tick')),'flame shows resolved function names');
    } else assert(elements['cpu-flame'].children[0].textContent.includes('No PMU samples'));
}
checkFlame(expected);
assert(Math.abs(Number(elements.selection.width)-(spans[running].end-spans[running].start)/data.to*990)<1e-6,'Running click selects the full span');
const markerId=data.events.findIndex(sample=>sample.lane===lane && sample.kind===2 && sample.time===spans[running].start);
if (markerId>=0) {
    handlers.click({target:{closest:selector=>selector==='.event'?{dataset:{event:String(markerId)}}:null}});
    assert.strictEqual(elements['flame-panel'].style.display,'','Running entry marker opens the flame');
    checkFlame(expected);
}
handlers.click(event(blocked,spans[blocked].start));
assert.strictEqual(elements.summary.textContent,prior);
handlers.pointerdown(event(running,dragStart));
handlers.pointermove(event(running,dragEnd));
handlers.pointercancel();
assert.strictEqual(elements.summary.textContent,prior,'cancel restores selection');
assert.strictEqual(root.captures,1); assert.strictEqual(root.releases,1);
assert.strictEqual(elements.zoom.textContent,full,'cancel does not zoom');
handlers.pointerdown(event(running,dragStart));
handlers.pointermove(event(running,dragEnd));
handlers.pointerup(event(running,dragEnd));
assert.strictEqual(root.captures,2); assert.strictEqual(root.releases,2);
assert.notStrictEqual(elements.zoom.textContent,full,'lane drag zooms');
assert.strictEqual(elements['stack-panel'].style.display,'none');
assert.strictEqual(elements['flame-panel'].style.display,'');
const inDrag=event=>event.kind===0 && event.time>=dragStart && event.time<dragEnd;
const all=data.events.filter(inDrag).length;
if (!live) assert(all>expected,'fixture must include other TID PMU samples');
checkFlame(data.events.filter(event=>inDrag(event) && event.lane===lane).length);
handlers.click(event(blocked,spans[blocked].start));
assert.strictEqual(elements['flame-panel'].style.display,'','drag-cross click suppressed');
flush();
handlers.click(event(blocked,spans[blocked].start));
assert.strictEqual(elements['flame-panel'].style.display,'none');
assert.strictEqual(elements['stack-panel'].style.display,'');
if (!live) {
    assert(elements['stack-lines'].children.some(child=>child.textContent.includes('[kernel]')));
    assert(elements['stack-lines'].children.some(child=>child.textContent.includes('[user]')));
    assert(elements['stack-lines'].children.some(child=>child.textContent.includes('worker_tick')),'entry stack shows resolved user symbols');
    assert(elements['stack-lines'].children.some(child=>child.textContent.includes('schedule_timeout')),'entry stack shows resolved kernel symbols');
}
assert(!/class="grip"/.test(svg),'lane side grips are removed');
assert(others(lane).every(track=>track.transform===undefined),'earlier drag zoomed only its lane');
handlers.click(reset);
assert.strictEqual(elements.zoom.textContent,full,'Reset restores the full window');
assert.strictEqual(tracks[lane].transform,identity,'Reset restores identity transform');
dragLane(data.to*0.25,data.to*0.75);
assert.strictEqual(elements.zoom.textContent,`×2.0 · ${Math.round(data.to*0.5)} ns window`,'lane drag zooms to the dragged range');
assert(tracks[lane].transform.startsWith('translate(190 0) scale(2 1)'),`tracks rescale: ${tracks[lane].transform}`);
assert(others(lane).every(track=>track.transform===undefined),'other lanes keep the full window');
if (data.lanes.length > 1) {
    const other=lane===0?1:0;
    handlers.click(resetOf(other));
    assert.strictEqual(tracks[other].transform,identity,'another lane Reset affects only that lane');
    assert(tracks[lane].transform.startsWith('translate(190 0) scale(2 1)'),'dragged lane stays zoomed after another lane resets');
}
const stamp = value => data.to*0.5 < 2e6 ? `${Math.round(value)} ns` : `${(value/1e6).toFixed(3)} ms`;
assert.strictEqual(ticks[lane*6].textContent,`+${stamp(data.to*0.25)}`,'ticks follow the visible range');
handlers.click(reset);
dragLane(data.to*0.6,data.to*0.4);
assert.strictEqual(elements.zoom.textContent,`×5.0 · ${Math.round(data.to*0.2)} ns window`,'reverse drag zooms the same range');
handlers.click(reset);
assert.strictEqual(elements.zoom.textContent,full);
assert.strictEqual(tracks[lane].transform,identity);
const midpoint=(spans[running].start+spans[running].end)/2;
handlers.pointerdown(event(running,midpoint));
handlers.pointerup(event(running,midpoint));
handlers.click(event(running,midpoint));
assert.strictEqual(elements['flame-panel'].style.display,'','pointer tap opens the flame');
checkFlame(expected);
flush();
const partEnd=Math.min(data.to,Math.max(midpoint,spans[running].start+data.to*0.005));
handlers.pointerdown(event(running,spans[running].start));
handlers.pointermove(event(running,partEnd));
handlers.pointerup(event(running,partEnd));
checkFlame(data.events.filter(sample=>sample.kind===0 && sample.lane===lane && sample.time>=spans[running].start && sample.time<partEnd).length);
if (!live) {
    const document={documentElement:root,getElementById:id=>elements[id],createElementNS:element};
    const selected=data.events.filter(sample=>sample.kind===0 && sample.lane===lane && sample.time>=spans[running].start && sample.time<spans[running].end);
    assert(selected.length>=2);
    const original={frames:data.frames};
    const eventStacks=selected.map(sample=>sample.stack);
    data.frames=[
        [{context:'user',name:'same',module:'/a.so',address:'0x100',ip:'0x100',offset:null,reason:null,query:''}],
        [{context:'user',name:'same',module:'/a.so',address:'0x100',ip:'0x101',offset:'0x1',reason:null,query:''}],
        [{context:'user',name:'same',module:'/b.so',address:'0x100',ip:'0x100',offset:null,reason:null,query:''}],
    ];
    selected.forEach((sample,index)=>sample.stack=index===0?0:1);
    elements['timeline-data'].textContent=JSON.stringify(data);
    vm.runInNewContext(script,{document,JSON,Map,Math,Object,Number,String,Array,setTimeout:callback=>timers.push(callback)});
    handlers.click(event(running,midpoint));
    assert.strictEqual(elements['cpu-flame'].children.length,2,'same function at different offsets merges');
    selected[0].stack=2;
    elements['timeline-data'].textContent=JSON.stringify(data);
    vm.runInNewContext(script,{document,JSON,Map,Math,Object,Number,String,Array,setTimeout:callback=>timers.push(callback)});
    handlers.click(event(running,midpoint));
    assert.strictEqual(elements['cpu-flame'].children.length,3,'same function name in different modules stays separate');
    selected.forEach((sample,index)=>sample.stack=eventStacks[index]);
    data.frames=original.frames;
}
console.log(`PASS ${path}: ${data.lanes.length} lanes, ${data.events.length} events, selected ${expected}/${all} PMU samples, scaled SVG drag, lane drag zoom, Reset, entry stacks, exclusive details, cancel/release/click suppression`);
