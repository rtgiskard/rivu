// Musical spectra are packed newest first, 96 bands per row.
struct Scene {
    clock: vec4f, // seconds, energy, onset, bloom
    primary: vec4f,
    secondary: vec4f,
    background: vec4f,
    size: vec4f, // width, height, sub-row time, transition phase
    bands: vec4f,
    motion: vec4f, // wave phase, forward travel, stereo sway, inertial surge
    history: array<vec4f, 1152>,
}
@group(0) @binding(0) var<uniform> scene: Scene;
@group(0) @binding(1) var source: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;
@group(0) @binding(3) var glow: texture_2d<f32>;

fn rotate(p: vec2f, a: f32) -> vec2f {
    return mat2x2f(cos(a), sin(a), -sin(a), cos(a)) * p;
}
fn band(x: f32, row: u32) -> f32 {
    let i = u32(x);
    let j = min(i + 1u, 95u);
    return mix(scene.history[row*24u+i/4u][i%4u], scene.history[row*24u+j/4u][j%4u], fract(x));
}
fn audio(x: f32, z: f32) -> f32 {
    let delay = z*46.;
    let age = select(delay+1.-scene.size.z,delay/max(.0001,scene.size.z),delay<=scene.size.z);
    let i = u32(age);
    return mix(band(x*95., i), band(x*95., min(47u,i+1u)), fract(age));
}
fn vortex() -> f32 {
    let p = scene.size.w;
    return smoothstep(6.,7.6,p)*(1.-smoothstep(10.,11.6,p));
}
fn rush() -> f32 {
    let p = scene.size.w;
    return smoothstep(9.4,10.4,p)*(1.-smoothstep(10.4,11.6,p));
}
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) light: vec3f,
    @location(1) edge: vec2f,
}
@vertex fn wave(@builtin(vertex_index) vertex: u32, @builtin(instance_index) layer: u32) -> Vertex {
    let t = scene.clock.x;
    let z = f32(layer)/95.;
    let x = f32(vertex/2u)/960.;
    let side = f32(vertex%2u)*2.-1.;
    let u = x*2.-1.;
    let a = x*6.2831853;
    let ring = vortex();
    let follow = audio(x,z);
    let flow = scene.motion.x;
    let b = scene.bands;
    let drift = sin(3.*u+flow-4.*z)+.42*cos(8.*u-1.3*flow+6.*z);
    let bend = u+(.035+.09*b.z+.045*b.y+.055*ring)*drift;
    let phase = flow*1.3-z*(2.9+b.y);
    let silk = sin(bend*4.7+phase)+.43*cos(bend*7.21-z*5.5-flow)+.22*sin(13.*bend+phase*1.47);
    let ripple = b.w*.09*sin(44.*u-15.*t+z*8.);
    let shock = audio(.12,z)*.15*cos(9.*abs(u)-5.*z);
    let sea = rotate(vec2f(u*(1.11+.65*z)+.075*drift+.2*scene.motion.z,
        -.12+(.62+.24*b.y)*z+(.15+.18*z+.13*b.x)*silk-.52*follow+shock+ripple), .09*sin(flow)+.13*scene.motion.z);
    let radius = (.23+1.02*z*z+.093*sin(3.*a-4.*t+7.*z)+.065*sin(a*5.+2.*t-5.*z)
        +.34*audio(abs(u),z*.58)*(.38+z)+.09*scene.motion.w)*(1.+rush()*1.9);
    let angle = a+t*.62+z*.3+4.8*smoothstep(6.,11.6,scene.size.w);
    let dir = vec2f(cos(angle),sin(angle));
    let aspect = min(scene.size.x,scene.size.y)/scene.size.xy;
    let tunnel = dir*aspect*radius;
    let hot = pow(.5+.5*cos(16.*z-t*2.5+sin(3.*u+t)),6.);
    let normal = mix(vec2f(0.,1.),dir,ring);
    let pos = mix(sea,tunnel,ring)+side*normal*(2.8+1.8*hot)/scene.size.xy;
    let primary = scene.primary.rgb;
    let secondary = scene.secondary.rgb;
    let aqua = primary * vec3f(.42,1.47,1.08);
    let blue = primary * vec3f(.29,.55,1.);
    let purple = secondary * vec3f(1.,.45,1.);
    var color = mix(aqua,blue,.5+.5*sin(4.*u+t+z*2.));
    color = mix(color,purple,.5+.5*cos(4.*u-1.9*t+z*2.5));
    color = mix(color,mix(aqua,purple,.5+.5*cos(a*2.+z*4.+t*1.5)),ring);
    let strength = (.18+.37*hot+.34*follow+.18*scene.clock.z)*(.35+.65*scene.clock.y);
    return Vertex(vec4f(pos.x,-pos.y,0.,1.),(color+.18*hot)*strength,vec2f(side,0.));
}
fn hash(id: u32) -> f32 {
    var h = id*747796405u+2891336453u;
    h = ((h >> ((h >> 28u)+4u)) ^ h)*277803737u;
    return f32((h >> 22u)^h)*2.3283064e-10;
}
@vertex fn particle(@builtin(vertex_index) vertex: u32, @builtin(instance_index) id: u32) -> Vertex {
    let t = scene.clock.x;
    let seed = hash(id*4u);
    let k = hash(id*4u+1u);
    let travel = scene.motion.y;
    let d = fract(hash(id*4u+2u)-travel);
    let drift = .036+.045*scene.bands.w;
    let xy = vec2f(seed-.5,hash(id*4u+3u)-.5+drift*sin(seed*43.+t*.55));
    let corner = vec2f(f32(vertex%2u),f32(vertex/2u))*2.-1.;
    let lift = audio(seed,k)*(.08+.12*scene.bands.z);
    let swirl = lift*vec2f(sin(scene.motion.x+seed*17.),cos(seed*6.+scene.motion.x));
    // Perspective turns integrated travel into faster motion near the viewer.
    let pos = rotate(xy+swirl,.038*t+vortex()*.33)*vec2f(2.16,2.46)/(d+.018)
        +corner*(1.3+5.*(1.-d)*k+6.*rush())/scene.size.xy;
    let color = mix(scene.primary.rgb,scene.secondary.rgb,k);
    let strength = (.95+scene.clock.y+scene.bands.w*3.+lift*3.)*(.3+k*k*k*1.6)*(1.-d)*smoothstep(0.,.05,d)*(.5+.5*sin(55.*seed+t*1.4));
    return Vertex(vec4f(pos,0.,1.),color*strength,corner);
}
@fragment fn light(v: Vertex) -> @location(0) vec4f {
    return vec4f(v.light*exp(-4.*dot(v.edge,v.edge)),1.);
}
@vertex fn quad(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32(i%2u),f32(i/2u))*4.-1.,0.,1.);
}
@fragment fn downsample(@builtin(position) p: vec4f) -> @location(0) vec4f {
    let texel = 1./vec2f(textureDimensions(source));
    let factor = select(2.,4.,textureDimensions(source).x == u32(scene.size.x));
    let uv = p.xy*factor*texel;
    var sum = vec3f(0.);
    for(var i=0u;i<4u;i++) {
        let offset = vec2f(f32(i%2u),f32(i/2u))*2.-1.;
        sum += textureSample(source,linear_sampler,uv+offset*texel*(factor*.25)).rgb;
    }
    return vec4f(sum*.25,1.);
}
fn finish_light(p: vec2f, halo: vec3f) -> vec4f {
    let q = p/scene.size.xy*2.-1.;
    var color = textureLoad(source,vec2i(p),0).rgb + halo;
    let haze = scene.primary.rgb*.17*exp(-3.*dot(q+vec2f(.5,.2),q+vec2f(.5,.2)))
        + scene.secondary.rgb*.15*exp(-3.*dot(q-vec2f(.65,.1),q-vec2f(.65,.1)));
    color = (haze+color/(1.+max(color-.53,vec3f(0.))*.83))*(1.-.11*dot(q,q));
    return vec4f(scene.background.rgb+color*smoothstep(.005,.19,scene.clock.y),1.);
}
@fragment fn direct(@builtin(position) p: vec4f) -> @location(0) vec4f {
    return finish_light(p.xy, vec3f(0.));
}
@fragment fn composite(@builtin(position) p: vec4f) -> @location(0) vec4f {
    let uv = p.xy/scene.size.xy;
    var halo = vec3f(0.);
    for(var i=0u;i<8u;i++) {
        let offset = rotate(vec2f(1.,0.),f32(i)*.785398)/scene.size.xy;
        halo += textureSampleLevel(glow,linear_sampler,uv+offset*4.,0.).rgb;
        halo += textureSampleLevel(glow,linear_sampler,uv+offset*13.,1.).rgb;
        halo += textureSampleLevel(glow,linear_sampler,uv+offset*37.,2.).rgb;
    }
    return finish_light(p.xy, halo*(scene.clock.w*.064));
}
