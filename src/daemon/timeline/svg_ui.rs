pub(super) const SCRIPT: &str = r#"<script type="text/ecmascript"><![CDATA[
(() => {
    'use strict';
    const root = document.documentElement, ns = root.namespaceURI;
    const data = JSON.parse(document.getElementById('timeline-data').textContent);
    const sparse = data.sparse;
    const samples = sparse ? sparse.samples : data.lanes.map((_,lane) => data.events.filter(event => event.kind === 0 && event.lane === lane).sort((a,b) => a.time-b.time));
    const lower = (list,time) => {
        let lo=0, hi=list.length;
        while (lo<hi) {const mid=(lo+hi)>>>1; if(list[mid].time<time) lo=mid+1; else hi=mid;}
        return lo;
    };
    const label = frame => `[${frame.context}] ${frame.name ? frame.name+(frame.module ? ` (${frame.module})` : '') : frame.ip}`;
    const key = frame => frame.name ? `${frame.context}:${frame.module || ''}:${frame.address || ''}` : `${frame.context}:${frame.ip}`;
    const detail = frame => frame.offset ? `${label(frame)}+${frame.offset} · ${frame.ip}` : `${label(frame)} · ${frame.reason || 'unavailable'}`;
    const stackValues = (stack,kind) => stack === null ? ['[stack unavailable]'] : data.frames[stack].map(kind === 'keys' ? key : kind === 'details' ? detail : label);
    const left = 190, width = 990, top = 118, row = 52;
    const minWindow = Math.min(1000, data.to);
    let lane = null, start = 0, end = 0, drag = null, mode = 'stack', suppressClick = false;
    const full = () => ({from:0, to:data.to});
    const views = data.lanes.map(full), tracks = root.querySelectorAll('.track');
    const current = () => views[lane ?? 0] || full();
    const node = (tag, attrs, text) => {
        const element = document.createElementNS(ns, tag);
        for (const [key,value] of Object.entries(attrs)) element.setAttribute(key,value);
        if (text !== undefined) element.textContent = text;
        return element;
    };
    const point = event => {
        const p = root.createSVGPoint(); p.x = event.clientX; p.y = event.clientY;
        return p.matrixTransform(root.getScreenCTM().inverse());
    };
    const time = (x,view) => Math.max(0,Math.min(data.to,view.from+(x-left)/width*(view.to-view.from)));
    const stamp = (value,view=current()) => (view.to-view.from) < 2e6 ? `${Math.round(value)} ns` : `${(value/1e6).toFixed(3)} ms`;
    function axis() {
        const ticks = root.querySelectorAll('.tick');
        for (let index=0; index<views.length; index++) {
            const view = views[index];
            for (let tick=0; tick<6; tick++) {
                const tickNode = ticks[index*6+tick];
                if (tickNode) tickNode.textContent = `+${stamp(view.from+(view.to-view.from)*tick/5,view)}`;
            }
        }
        const view = current();
        document.getElementById('zoom').textContent = `×${(data.to/(view.to-view.from)).toFixed(1)} · ${Math.round(view.to-view.from)} ns window`;
    }
    function applyView(index) {
        const view = views[index], scale = data.to/(view.to-view.from), offset = view.from/data.to*width;
        tracks[index].setAttribute('transform',`translate(${left} 0) scale(${scale} 1) translate(${-(left+offset)} 0)`);
        if (lane !== null) selection(); else axis();
    }
    function selection() {
        const rect = document.getElementById('selection'), view = views[lane];
        axis();
        const unit = width/(view.to-view.from);
        const from = Math.max(left,left+(start-view.from)*unit), to = Math.min(left+width,left+(end-view.from)*unit);
        rect.setAttribute('x',from); rect.setAttribute('width',Math.max(to-from,0));
        rect.setAttribute('y',top+lane*row);
        document.getElementById('summary').textContent = `TID ${data.lanes[lane].tid} · instance ${data.lanes[lane].generation} · +${stamp(start)} — +${stamp(end)}`;
        document.getElementById('stack-panel').style.display = mode === 'stack' ? '' : 'none';
        document.getElementById('flame-panel').style.display = mode === 'flame' ? '' : 'none';
    }
    function showStack(stack,state,wait) {
        mode = 'stack'; selection();
        const lines = document.getElementById('stack-lines'); lines.replaceChildren();
        document.getElementById('stack-heading').textContent = `${state} · entry stack`;
        const frames = [...stackValues(stack,'details')];
        if (!frames.some(frame => frame.startsWith('[user]'))) frames.push('[user stack not captured or unavailable]');
        if (wait) {
            const flags = ['kernel stack error','user stack error','kernel stack truncated','user stack truncated','missing wakeup','incomplete at recording boundary','task exited','early wakeup','preempted'].filter((_,bit) => wait.flags & (1<<bit));
            const observed = wait.observed;
            const identity = observed
                ? `Observed ${observed.source} · thread generation=${observed.thread_generation} process generation=${observed.process_generation}`
                : `Captured entry ${wait.entry_ns} · task start boottime ${wait.task_start_ns}`;
            frames.unshift(identity,
                ...(observed ? [`Captured entry ${wait.entry_ns} · confirmed ${observed.confirmed_ns} · confirmed after entry=${observed.confirmed_after_entry}`,
                    `Observed start ticks=${observed.source === 'PROC' ? observed.start_ticks : 'unavailable'} · identity flags=${observed.flags} (uncertain=${!!(observed.flags & 1)})`] : []),
                `Wait ${wait.start_ns} — ${wait.end_ns} · ${BigInt(wait.end_ns)-BigInt(wait.start_ns)} ns`,
                `CPU entry=${wait.entry_cpu ?? 'unknown'} wake(waker)=${wait.wake_cpu ?? 'unknown'} run=${wait.run_cpu ?? 'unknown'}`,
                `Stack helper results (${wait.stack_helper_mode === 'stack_id' ? 'stack IDs, not byte counts' : 'byte counts'}): kernel=${wait.kernel_result} user=${wait.user_result}`,
                `Captured stack depth: kernel=${wait.kernel_depth ?? 'unknown'} user=${wait.user_depth ?? 'unknown'}`,
                `Flags: ${flags.join(', ') || 'none'} · query clipped start=${wait.clipped_start} end=${wait.clipped_end}`);
        }
        frames.forEach((frame,index) => {
            const text = node('text',{x:0,y:index*17},frame.slice(0,150));
            text.appendChild(node('title',{},frame)); lines.appendChild(text);
        });
    }
    function flame() {
        mode = 'flame'; selection();
        const container = document.getElementById('cpu-flame'); container.replaceChildren();
        const tree = {name:'all',count:0,children:new Map()};
        const list = samples[lane], stop = lower(list,end);
        for (let id=lower(list,start); id<stop; id++) {
            const event = list[id];
            tree.count++; let branch = tree;
            const stack = stackValues(event.stack,'labels');
            const keys = stackValues(event.stack,'keys');
            for (let index=0; index<stack.length; index++) {
                const name=stack[index], key=keys[index];
                if (!branch.children.has(key)) branch.children.set(key,{name,count:0,children:new Map()});
                branch = branch.children.get(key); branch.count++;
            }
        }
        if (!tree.count) {container.appendChild(node('text',{x:20,y:20},'No PMU samples in this time selection')); return;}
        const maxDepth = data.frames.reduce((depth,stack) => Math.max(depth,stack.length),1);
        const bottom = 60+(maxDepth+1)*16;
        function draw(branch,x,w,depth) {
            const y = bottom-depth*16, group = node('g',{});
            group.appendChild(node('title',{},`${branch.name} (${branch.count} PMU samples, ${(100*branch.count/tree.count).toFixed(2)}%)`));
            group.appendChild(node('rect',{x,y,width:Math.max(w-.2,0),height:15,fill:`hsl(${22+(depth*13)%30} 80% ${58+(depth%3)*5}%)`}));
            if (w>45) group.appendChild(node('text',{x:x+3,y:y+11},branch.name.slice(0,Math.max(0,Math.floor(w/7)-1))));
            container.appendChild(group); let cursor = x;
            for (const child of [...branch.children.values()].sort((a,b) => a.name.localeCompare(b.name))) {
                const childWidth = w*child.count/branch.count;
                draw(child,cursor,childWidth,depth+1); cursor += childWidth;
            }
        }
        draw(tree,10,1180,0);
    }
    function extend(event) {
        const x = point(event).x;
        if (!drag.moved && Math.abs(x-drag.x)<3) return;
        if (!drag.moved) root.setPointerCapture(drag.pointer);
        drag.moved = true; lane = drag.lane;
        const a = time(drag.x,views[drag.lane]), b = time(x,views[drag.lane]);
        start = Math.min(a,b); end = Math.max(a,b); mode = 'flame'; selection();
    }
    root.addEventListener('pointerdown',event => {
        const group = event.target.closest('.lane'); if (!group) return;
        drag = {x:point(event).x,lane:Number(group.dataset.lane),moved:false,previous:{lane,start,end,mode},pointer:event.pointerId};
    });
    root.addEventListener('pointermove',event => { if (drag) extend(event); });
    root.addEventListener('pointerup',event => {
        if (!drag) return;
        extend(event);
        const moved = drag.moved, index = drag.lane;
        if (moved) root.releasePointerCapture(drag.pointer);
        drag = null;
        if (!moved) return;
        suppressClick=true; setTimeout(() => {suppressClick=false;},0);
        const span = Math.min(data.to,Math.max(end-start,minWindow)), from = Math.max(0,Math.min(start,data.to-span));
        views[index] = {from,to:from+span}; applyView(index); flame();
    });
    root.addEventListener('pointercancel',() => {
        if (!drag) return;
        if (drag.moved) root.releasePointerCapture(drag.pointer);
        ({lane,start,end,mode}=drag.previous); drag=null;
        if (lane !== null) selection();
        else {
            axis();
            document.getElementById('selection').setAttribute('width',0);
            document.getElementById('summary').textContent=sparse ? 'Click a wait or lane · drag in a lane to zoom' : 'Click Running or S/D · drag in a lane to zoom';
            document.getElementById('stack-panel').style.display='';
            document.getElementById('flame-panel').style.display='none';
        }
    });
    root.addEventListener('click',event => {
        const reset = event.target.closest('.zoom-reset');
        if (reset) {const index = Number(reset.dataset.lane); views[index] = full(); applyView(index); return;}
        if (suppressClick) {suppressClick=false; return;}
        const range = sparse && event.target.closest('.lane-range');
        if (range && !event.target.closest('.span')) {
            lane=Number(range.closest('.lane').dataset.lane); start=views[lane].from; end=views[lane].to; flame(); return;
        }
        const rect = event.target.closest('.span');
        if (rect) {
            lane=Number(rect.closest('.lane').dataset.lane);
            const span=data.lanes[lane].spans[Number(rect.dataset.span)];
            start=span.start; end=span.end;
            if (span.state==='Running') {flame(); return;}
            showStack(span.stack,span.state==='Sleep' ? 'S' : span.state==='Uninterruptible' ? 'D' : span.state,
                sparse?.waits[lane][Number(rect.dataset.span)]);
        } else {
            const marker=event.target.closest('.event'); if (!marker) return;
            const sample=data.events[Number(marker.dataset.event)];
            lane=sample.lane;
            const span=data.lanes[lane].spans.find(span=>span.state==='Running' && span.start<=sample.time && sample.time<span.end);
            if (span) {start=span.start; end=span.end; flame(); return;}
            start=sample.time; end=Math.min(data.to,start+1);
            showStack(sample.stack,['PMU','OUT','IN','WAKE','WAKE_NEW'][sample.kind] || 'Unknown');
        }
    });
})();
]]></script>"#;
