const clip=x=>Math.max(0,Math.min(1,x)), ease=x=>clip(x)**2*(3-2*clip(x)),mix=(a,b,t)=>a+(b-a)*t;
let gl,draw,frame=0,point=[-1,-1],linger=0;
// The typographic mask is rasterized locally; the GPU only handles the ink.
function shader(){
 const c=$('canvas');gl=c.getContext('webgl',{alpha:true,premultipliedAlpha:false,antialias:false,preserveDrawingBuffer:true});if(!gl)return;
 const pg=gl.createProgram();function part(kind,src){let s=gl.createShader(kind);gl.shaderSource(s,src);gl.compileShader(s);if(!gl.getShaderParameter(s,gl.COMPILE_STATUS))throw Error(gl.getShaderInfoLog(s));gl.attachShader(pg,s)}
 part(gl.VERTEX_SHADER,'attribute vec2 position; varying vec2 uv; void main(){uv=position*vec2(.5,-.5)+.5;gl_Position=vec4(position,0.,1.);}');
 part(gl.FRAGMENT_SHADER,`precision highp float;
 varying vec2 uv;uniform sampler2D mask;uniform vec2 mouse;uniform float time,phase,heat;
 float hash(vec2 p){vec3 a=fract(vec3(p.xyx)*vec3(.1031,.1030,.0973));a+=dot(a,a.yzx+33.33);return fract((a.x+a.y)*a.z);}
 float bayer(vec2 p){p=mod(floor(p),2.);return 2.*abs(p.x-p.y)+p.y;}
 void main(){
 vec2 grid=vec2(310.,117.);vec2 pix=floor(uv*grid);vec2 q=(pix+.5)/grid;
 float rnd=hash(pix),stripe=hash(vec2(pix.y,1.));float d=length((mouse-q)*vec2(2.65,1.));
 float touch=heat*exp(-d*d*15.);float dissolve=smoothstep(.0,.62,phase);
 float sweep=sin(q.x*6.2-q.y*3.2+time*.52+sin(q.y*6.+time*.44)*.94);
 float edge=smoothstep(.29,1.02,q.y-.125*sweep);
 float torn=smoothstep(.73,.99,stripe)*edge;
 q.x+=floor((stripe-.5)*(torn*17.+touch*26.+dissolve*150.))/grid.x;
 float body=texture2D(mask,q).a;
 float echo=texture2D(mask,q+vec2((rnd-.5)*.058,.032+stripe*.04)).a;
 float pat=(bayer(pix)*16.+bayer(pix/2.)*4.+bayer(pix/4.))/64.;
 float v=1.-.045*edge-.62*edge*edge+touch*.15-.12*max(0.,sweep)*edge;
 float ink=step(pat,v-.035*rnd-dissolve)*body;
 ink=max(ink,echo*step(.81,rnd)*edge*(1.-dissolve));
 vec3 col=mix(vec3(.94,.935,.9),vec3(1.,.33,.13),smoothstep(.18,.65,touch)*step(.2,pat));
 gl_FragColor=vec4(col,ink);
 }`);
 gl.linkProgram(pg);if(!gl.getProgramParameter(pg,gl.LINK_STATUS))throw Error(gl.getProgramInfoLog(pg));gl.useProgram(pg);gl.bindBuffer(gl.ARRAY_BUFFER,gl.createBuffer());gl.bufferData(gl.ARRAY_BUFFER,new Float32Array([-1,-1,3,-1,-1,3]),gl.STATIC_DRAW);const pos=gl.getAttribLocation(pg,'position');gl.enableVertexAttribArray(pos);gl.vertexAttribPointer(pos,2,gl.FLOAT,false,0,0);
 const mask=document.createElement('canvas');mask.width=1240;mask.height=468;let ctx=mask.getContext('2d');ctx.scale(4,4);ctx.translate(12,11);ctx.fill(new Path2D($('#logotype').getAttribute('d')));gl.bindTexture(gl.TEXTURE_2D,gl.createTexture());for(let k of [gl.TEXTURE_MIN_FILTER,gl.TEXTURE_MAG_FILTER])gl.texParameteri(gl.TEXTURE_2D,k,gl.NEAREST);for(let k of [gl.TEXTURE_WRAP_S,gl.TEXTURE_WRAP_T])gl.texParameteri(gl.TEXTURE_2D,k,gl.CLAMP_TO_EDGE);gl.texImage2D(gl.TEXTURE_2D,0,gl.RGBA,gl.RGBA,gl.UNSIGNED_BYTE,mask);
 const loc=n=>gl.getUniformLocation(pg,n),t=loc('time'),m=loc('mouse'),p=loc('phase'),h=loc('heat');c.width=1240;c.height=468;gl.viewport(0,0,c.width,c.height);
 draw=now=>{gl.uniform1f(t,reduced?1:now/1000);gl.uniform1f(p,progress);gl.uniform1f(h,reduced?0:clip((linger-now)/650));gl.uniform2f(m,...point);gl.drawArrays(gl.TRIANGLES,0,3)};draw(0);$('#still').style.display='none';c.onwebglcontextlost=()=>{$('#still').style.display='';draw=null};
}
try{shader()}catch(e){console.warn(e)}
let box,layout,span;
function measure(){if(reduced)return;const r=zone.getBoundingClientRect(),w=r.width,h=r.height,phone=w<=620,narrow=w<=800;span=$('.track').offsetHeight-$('.stage').offsetHeight;
 const pts=phone?[[.07,.175],[.68,.145],[.78,.53],[.09,.535],[.395,.552]]:narrow?[[.055,.164],[.77,.185],[.88,.534],[.045,.524],[.405,.133]]:[[.108,.232],[.8,.19],[.865,.505],[.075,.58],[.485,.136]];
 box={w,h};layout=nodes.map((el,i)=>{let x=Math.min(pts[i][0]*w,w-el.offsetWidth-12),y=pts[i][1]*h-18,slot=rows[i].querySelector('.agent').getBoundingClientRect(),tx=slot.x-r.x,ty=slot.y-r.y+slot.height/2-18;return{x,y,tx,ty}});paint()}
function land(on){const stage=$('.stage');if(on===stage.classList.contains('landed'))return;const [from,to]=on?[nodes,rows]:[rows,nodes],i=from.indexOf(document.activeElement);stage.classList.toggle('landed',on);if(i>=0)to[i].focus({preventScroll:true})}
function paint(){if(reduced)return;progress=clip(scrollY/span);const a=1-ease((progress-.04)/.49),b=box.w>620?ease((progress-.51)/.38):ease((progress-.64)/.28);art.style.opacity=a;pitch.style.opacity=1-ease(progress/.28);pitch.style.visibility=progress>.28?'hidden':'';term.style.visibility=b?'visible':'hidden';term.style.opacity=b;end.style.visibility=progress>.25?'hidden':'';
 let lines='',{w,h}=box;layout.forEach(({x,y,tx,ty},i)=>{const k=ease((progress-i*.027)/.84),el=nodes[i],l=mix(x,tx,k),top=mix(y,ty,ease((progress-.08+i*.012)/.79));el.style.left=l+'px';el.style.top=top+'px';el.classList.toggle('active',i===picked&&progress>.6);el.querySelector('small').style.opacity=1-ease(progress/.3);
 if(progress<.88&&w>620){let startX=l+10,startY=top+18,midX=w*.48,midY=h*.425;let sx=startX,sy=startY+(startY<midY?40:-25);let elbow=sy+(midY-sy)*.51;const fade=(1-ease((progress-.13)/.42));lines+=`<path d="M${sx} ${sy}V${elbow}H${midX}V${midY}" stroke="#57584f" stroke-opacity="${fade*.6}" stroke-dasharray="2 5" fill="none"/><rect x="${sx-2}" y="${elbow-2}" width="5" height="5" fill="#94958b" opacity="${fade}"/>`}});wires.innerHTML=lines;land(progress>=.95);art.style.background='var(--ground)';art.style.maskImage='linear-gradient(90deg,transparent,#000 3%,#000 95%,transparent)';[...meter.children].forEach((e,i)=>e.classList.toggle('on',i===Math.round(progress*30)));if(draw&&progress<.62)wake()}
let last=0;function tick(now){frame=0;if(!draw||progress>.62||document.hidden||reduced)return;if(now-last>40){draw(now);last=now}wake()}function wake(){if(!frame&&draw&&!reduced&&progress<.62)frame=requestAnimationFrame(tick)}
if(!reduced){measure();document.fonts.ready.then(measure);new ResizeObserver(measure).observe($('.console'));window.addEventListener('resize',measure);window.addEventListener('scroll',paint,{passive:true});document.addEventListener('visibilitychange',wake);zone.addEventListener('pointermove',e=>{const r=art.getBoundingClientRect();point=[(e.clientX-r.x)/r.width,(e.clientY-r.y)/r.height];linger=performance.now()+1000});wake()}
