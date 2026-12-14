// Pixel coordinates relative to the centre, with positive Y down.
struct Scene {
    // output side, pixels per logical pixel, inner radius, band count
    size: vec4f,
    // bar rotation, ring rotation, bar width, ring opacity
    motion: vec4f,
    // primary and secondary RGB, with bars/rings enabled in W
    primary: vec4f,
    secondary: vec4f,
    background: vec4f, // Bloom intensity in W
    energy: vec4f,
    levels: array<vec4f, 8>,
    panel: vec4f,
}
@group(0) @binding(0) var<uniform> scene: Scene;
@group(0) @binding(1) var source: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;
@group(0) @binding(3) var glow: texture_2d<f32>;
const TAU = 6.28318530718;

struct Bar {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @location(1) shape: vec3f,
    @location(2) color: vec3f,
}
@vertex fn bar(@builtin(vertex_index) i: u32, @builtin(instance_index) id: u32) -> Bar {
    var out: Bar;
    let n = u32(scene.size.w);
    if scene.primary.w == 0. || id >= 2u*n { return out; }
    let band = select(id-n, n-1u-id, id<n);
    let level = scene.levels[band/4u][band%4u];
    let step = TAU/(2.*scene.size.w);
    let angle = (f32(id)+.5)*step + scene.motion.x - TAU*.5;
    let axis = vec2f(cos(angle),sin(angle));
    let start = scene.size.z;
    let end = max(start+scene.size.y, scene.size.x*(.175+.25*level));
    let slope = .5*clamp(scene.motion.z*.015/.35,.004,.8*step);
    let y = select(start-1.,end+1.,i>=2u);
    let x = (y*slope+1.)*select(-1.,1.,(i&1u)!=0u);
    out.position = vec4f((axis*y+vec2f(-axis.y,axis.x)*x)*vec2f(2.,-2.)/scene.size.x,0.,1.);
    out.local = vec2f(x,y);
    out.shape = vec3f(start,end,slope);
    let base = scene.primary.rgb * (.6+.8*min(level,.5));
    out.color = mix(base,scene.secondary.rgb,max(0.,level*2.-1.))*(1.+.1*level*level);
    return out;
}
@fragment fn bar_light(b: Bar) -> @location(0) vec4f {
    let width = b.local.y*b.shape.z;
    let radius = min(min(width,2.*scene.size.y),.5*(b.shape.y-b.shape.x));
    let d = vec2f(abs(b.local.x)-width,max(b.shape.x-b.local.y,b.local.y-b.shape.y))+radius;
    let dist = length(max(d,vec2f(0.)))+min(max(d.x,d.y),0.)-radius;
    return vec4f(b.color*clamp(.5-dist,0.,1.),1.);
}

// Each strip covers only the narrow annulus being shaded. The phase is
// continuous at the seam, so segment edges don't require per-pixel atan2.
struct Ring {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @location(1) shape: vec3f,
    @location(2) color: vec3f,
}
@vertex fn ring(@builtin(vertex_index) i: u32, @builtin(instance_index) id: u32) -> Ring {
    var out: Ring;
    if scene.secondary.w == 0. { return out; }
    let e = scene.energy;
    let a = scene.primary.rgb;
    let b = scene.secondary.rgb;
    let rotation = scene.motion.y;
    var radius = .65;
    var width = 1.5;
    var color = b*.35;
    var segments = 0.;
    var phase = 0.;
    var span = TAU;
    switch id {
        case 1u: { segments=8.; phase=rotation+3.*e.z; width+=2.*e.z; color=mix(a,b,.5)*(.4+.6*e.z); }
        case 2u: { radius=.75; segments=16.; phase=.5*rotation+2.*e.w; width=2.; color=b*(.5+min(.5,e.w)); }
        case 3u: { radius=.85; segments=24.; phase=rotation; width=1.; color=a*.6; }
        case 4u: { radius=.92+.02*e.x; width=2.+2.*e.x; color=mix(b,a,.5*e.x); }
        case 5u: { radius=1.+e.x*.025*scene.panel.x/scene.size.z; color=a; }
        case 6u: { radius=.45; phase=rotation; span=TAU*.4*e.y; width=1.+2.*e.y; }
        default: {}
    }
    radius *= scene.size.z;
    let t = f32(i/2u)/256.;
    let angle = t*span+phase;
    let half_width = width*scene.size.y*.5;
    let r = max(0.,radius+select(-1.,1.,(i&1u)!=0u)*(half_width+1.));
    out.position = vec4f(vec2f(cos(angle),-sin(angle))*r*2./scene.size.x,0.,1.);
    out.local = vec2f(r-radius,t*segments);
    out.shape = vec3f(half_width,segments,TAU*radius/max(1.,segments));
    out.color = color*scene.motion.w;
    return out;
}
@fragment fn ring_light(r: Ring) -> @location(0) vec4f {
    var d = abs(r.local.x)-r.shape.x;
    if r.shape.y>0. { d=max(d,(abs(fract(r.local.y)-.37)-.29)*r.shape.z); }
    return vec4f(r.color*clamp(.5-d,0.,1.),1.);
}

@vertex fn quad(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32(i%2u),f32(i/2u))*4.-1.,0.,1.);
}
@fragment fn downsample(@builtin(position) p: vec4f) -> @location(0) vec4f {
    let side = f32(textureDimensions(source).x);
    let step = select(2.,4.,side==scene.size.x);
    let uv = p.xy*step/side;
    if step==2. { return textureSampleLevel(source,linear_sampler,uv,0.); }
    var sum = vec3f(0.);
    for(var i=0u;i<4u;i++) {
        let offset = vec2f(f32(i%2u),f32(i/2u))*2.-1.;
        sum += textureSampleLevel(source,linear_sampler,uv+offset/side,0.).rgb;
    }
    return vec4f(sum*.25,1.);
}
fn finish(p: vec2f, halo: vec3f) -> vec4f {
    let light = textureLoad(source,vec2i(p),0).rgb;
    let peak = max(light.r,max(light.g,light.b));
    let base = mix(scene.background.rgb,light/max(1.,peak),clamp(peak*3.,0.,1.));
    return vec4f(base+halo*(1.-min(1.,peak)),1.);
}
@fragment fn direct(@builtin(position) p: vec4f) -> @location(0) vec4f {
    return finish(p.xy,vec3f(0.));
}
@fragment fn composite(@builtin(position) p: vec4f) -> @location(0) vec4f {
    let uv = p.xy/scene.size.x;
    let halo = textureSampleLevel(glow,linear_sampler,uv,0.).rgb*.32
             + textureSampleLevel(glow,linear_sampler,uv,1.).rgb*.50
             + textureSampleLevel(glow,linear_sampler,uv,2.).rgb*.72;
    return finish(p.xy,halo*scene.background.w);
}
