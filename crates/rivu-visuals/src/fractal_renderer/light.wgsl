// Two packed segments per vec4. FLOW is set by the program definition.
const PAIRS = select(378u, 1656u, FLOW);
const SPARKS = select(384u, 192u, FLOW);
struct Scene {
    // Target dimensions, active line count and bloom intensity.
    params: vec4f,
    // Visible half-extents and coordinate unpack scale.
    view: vec4f,
    primary: vec4f,
    secondary: vec4f,
    lines: array<vec4u, PAIRS>,
}
@group(0) @binding(0) var<uniform> scene: Scene;
@group(0) @binding(1) var source: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;
@group(0) @binding(3) var glow: texture_2d<f32>;

struct Line {
    a: vec2f,
    b: vec2f,
    power: f32,
    color: vec3f,
}
fn line_at(index: u32) -> Line {
    let pair = scene.lines[index/2u];
    let words = select(pair.xy,pair.zw,(index&1u)!=0u);
    let x = vec2f(words & vec2u(8191u));
    let y = vec2f((words >> vec2u(13u)) & vec2u(8191u));
    let power = f32((words.x>>26u) | ((words.y>>20u)&960u))/1023.;
    let color = mix(scene.primary.rgb,scene.secondary.rgb,f32(words.y>>30u)*.5);
    let scale = min(scene.params.x,scene.params.y)*.47*scene.view.z;
    return Line((vec2f(x.x,y.x)/4095.5-1.)*scale,(vec2f(x.y,y.y)/4095.5-1.)*scale,power,color);
}
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @location(1) shape: vec2f,
    @location(2) color: vec3f,
}
fn ribbon(i: u32, a: vec2f, b: vec2f, width: f32, color: vec3f) -> Vertex {
    let len = max(length(b-a),.0001);
    let axis = (b-a)/len;
    let extent = 3.*width+1.;
    let x = select(-extent,len+extent,i>=2u);
    let y = select(-extent,extent,(i&1u)!=0u);
    let p = a+axis*x+vec2f(-axis.y,axis.x)*y;
    let size = scene.view.xy*min(scene.params.x,scene.params.y);
    return Vertex(vec4f(p*vec2f(2.,-2.)/size,0.,1.),vec2f(x,y),vec2f(len,width),color);
}
@vertex fn stroke(@builtin(vertex_index) i:u32,@builtin(instance_index) id:u32) -> Vertex {
    var empty: Vertex;
    if id>=u32(scene.params.z) { return empty; }
    let l = line_at(id);
    let core = mix(l.color,vec3f(1.),select(.56,.06,FLOW)*l.power*l.power);
    let width = max(.6,min(scene.params.x,scene.params.y)/960.)*select(.47+.95*l.power,.58+1.05*l.power,FLOW);
    return ribbon(i,l.a,l.b,width,core*l.power*select(2.9,1.55,FLOW));
}
// Seed motes on the moving filaments. Their brightness follows the pulse
// already travelling along each branch, including the decay to silence.
@vertex fn spark(@builtin(vertex_index) i:u32,@builtin(instance_index) id:u32) -> Vertex {
    let count = u32(scene.params.z);
    var empty: Vertex;
    if id>=count {return empty;}
    let l = line_at(id*max(count,SPARKS)/SPARKS);
    let seed = fract(vec3f(.7548777,.5698403,.438579)*f32(id+1u));
    let offset = (seed.xy-.5)*min(scene.params.x,scene.params.y)*select(.042,.055,FLOW);
    let p = mix(l.a,l.b,seed.z)+offset*(1.+l.power);
    let tail = normalize(offset+vec2f(.001))*select(5.*l.power+.5,.35,FLOW);
    let brightness = select(3.*l.power*l.power,l.power*.22,FLOW)*(.4+seed.x);
    return ribbon(i,p,p+tail,.55+seed.y*select(.7,.5,FLOW),l.color*brightness);
}
@fragment fn light(v:Vertex) -> @location(0) vec4f {
    let d = vec2f(v.local.x-clamp(v.local.x,0.,v.shape.x),v.local.y);
    let r2 = dot(d,d)/(v.shape.y*v.shape.y);
    var intensity = exp2(-r2)+.16*exp2(-.36*r2);
    if FLOW {
        // Adjacent segments split coverage at their shared endpoint. Very
        // short segments contribute proportionally instead of stacking caps.
        let coverage = clamp(v.local.x+.5,0.,1.)-clamp(v.local.x-v.shape.x+.5,0.,1.);
        intensity *= coverage;
    }
    return vec4f(v.color*intensity,1.);
}
@vertex fn quad(@builtin(vertex_index) i:u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32(i%2u),f32(i/2u))*4.-1.,0.,1.);
}
@fragment fn downsample(@builtin(position) p:vec4f) -> @location(0) vec4f {
    let side = vec2f(textureDimensions(source));
    if side.x!=scene.params.x {return textureSampleLevel(source,linear_sampler,p.xy*2./side,0.);}
    var sum = vec3f(0.);
    for(var i=0u;i<4u;i++) {
        let offset = vec2f(f32(i%2u),f32(i/2u))*2.-1.;
        sum += textureSampleLevel(source,linear_sampler,(p.xy*4.+offset)/side,0.).rgb;
    }
    return vec4f(sum*.25,1.);
}
fn finish(p: vec2f, halo: vec3f) -> vec4f {
    let energy = textureLoad(source,vec2i(p),0).rgb + halo;
    let peak = max(energy.r,max(energy.g,energy.b));
    return vec4f(energy/max(.0001,peak),1.-exp2(-1.7*peak));
}
@fragment fn direct(@builtin(position) p:vec4f) -> @location(0) vec4f {
    return finish(p.xy,vec3f(0.));
}
@fragment fn composite(@builtin(position) p:vec4f) -> @location(0) vec4f {
    let uv = p.xy/scene.params.xy;
    let weights = select(vec3f(.52,.85,1.25),vec3f(.30,.42,.55),FLOW);
    let halo = textureSampleLevel(glow,linear_sampler,uv,0.).rgb*weights.x
             + textureSampleLevel(glow,linear_sampler,uv,1.).rgb*weights.y
             + textureSampleLevel(glow,linear_sampler,uv,2.).rgb*weights.z;
    return finish(p.xy,halo*scene.params.w);
}
