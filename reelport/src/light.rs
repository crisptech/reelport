//! HDR video to what an ordinary screen shows, on the processor (saved pictures); shaders/light.hlsl does the same for
//! everything drawn. From ITU-R BT.2100 (PQ and HLG), BT.2390 (the bend that fits bright light in) and BT.2087 (colours).

/// The paper white of HDR (ITU-R BT.2408), which becomes the screen's white; and the brightest a film is taken to be.
const WHITE: f64 = 203.0;
const PEAK: f64 = 1000.0;

/// How a stream's numbers stand for light, from its transfer characteristics (ITU-T H.273): 1 PQ, 2 HLG, else 0.
pub fn of_transfer(t: u8) -> u8 {
    match t {
        16 => 1,
        18 => 2,
        _ => 0,
    }
}

const M1: f64 = 0.1593017578125;
const M2: f64 = 78.84375;
const C: [f64; 3] = [0.8359375, 18.8515625, 18.6875];

fn pq(nits: f64) -> f64 {
    let p = (nits / 10000.0).clamp(0.0, 1.0).powf(M1);
    ((C[0] + C[1] * p) / (1.0 + C[2] * p)).powf(M2)
}

fn pq_light(v: f64) -> f64 {
    let p = v.clamp(0.0, 1.0).powf(1.0 / M2);
    10000.0 * ((p - C[0]).max(0.0) / (C[1] - C[2] * p)).powf(1.0 / M1)
}

fn hlg_scene(v: f64) -> f64 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.5 {
        v * v / 3.0
    } else {
        (((v - 0.55991073) / 0.17883277).exp() + 0.28466892) / 12.0
    }
}

fn bent(nits: f64) -> f64 {
    let top = pq(PEAK);
    let most = pq(WHITE) / top;
    let knee = 1.5 * most - 0.5;
    let e = (pq(nits) / top).min(1.0);
    if e <= knee {
        return nits;
    }
    let t = (e - knee) / (1.0 - knee);
    let (t2, t3) = (t * t, t * t * t);
    pq_light(((2.0 * t3 - 3.0 * t2 + 1.0) * knee + (t3 - 2.0 * t2 + t) * (1.0 - knee) + (3.0 * t2 - 2.0 * t3) * most) * top)
}

/// A function of 0 to 1, looked up and interpolated.
struct Looked(Vec<f32>);

impl Looked {
    fn new(f: impl Fn(f64) -> f64) -> Looked {
        Looked((0..=4097).map(|i| f((i as f64 / 4096.0).min(1.0)) as f32).collect())
    }

    fn at(&self, v: f32) -> f32 {
        let x = v.clamp(0.0, 1.0) * 4096.0;
        let i = x as usize;
        self.0[i] + (self.0[i + 1] - self.0[i]) * (x - i as f32)
    }
}

/// Turns colours of one kind of HDR into an ordinary screen's.
pub struct Shown {
    light: u8,
    /// PQ: the fourth root of the light of a number (by PEAK, up to 10); HLG: the square root of the scene's light. (Between
    /// two entries the light itself is too curved near black: dark colours came out up to 16 of 255 off.)
    lit: Looked,
    /// PQ: by what the light is multiplied, by the largest number; HLG: by the square root of the light by PEAK.
    scale: Looked,
    /// The fifth root HLG's brightness takes, by the fourth root.
    system: Looked,
    /// The screen's number of a light, by its square root.
    back: Looked,
}

impl Shown {
    /// None for ordinary video.
    pub fn new(light: u8) -> Option<Shown> {
        let by = |nits: f64| PEAK / WHITE * bent(nits) / nits.max(1e-4);
        let (lit, scale) = match light {
            1 => (Looked::new(|v| (pq_light(v) / PEAK).powf(0.25)), Looked::new(|v| by(pq_light(v).max(1e-3)))),
            2 => (Looked::new(|v| hlg_scene(v).sqrt()), Looked::new(|v| by((v * v * PEAK).max(1e-3)))),
            _ => return None,
        };
        Some(Shown { light, lit, scale, system: Looked::new(|v| v.powi(4).max(1e-6).powf(0.2)), back: Looked::new(|v| (v * v).powf(1.0 / 2.4)) })
    }

    pub fn show(&self, v: [f32; 3]) -> [f32; 3] {
        let mut c = v.map(|x| self.lit.at(x)).map(|x| x * x);
        let by = if self.light == 1 {
            c = c.map(|x| x * x);
            self.scale.at(v[0].max(v[1]).max(v[2]))
        } else {
            let y = 0.2627 * c[0] + 0.6780 * c[1] + 0.0593 * c[2];
            let g = self.system.at(y.max(0.0).sqrt().sqrt());
            c = c.map(|x| x * g);
            self.scale.at(c[0].max(c[1]).max(c[2]).sqrt())
        };
        let c = c.map(|x| x * by);
        let c = [
            1.660491 * c[0] - 0.587641 * c[1] - 0.072850 * c[2],
            -0.124550 * c[0] + 1.1329 * c[1] - 0.008349 * c[2],
            -0.018151 * c[0] - 0.100579 * c[1] + 1.11873 * c[2],
        ];
        let y = (0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]).clamp(0.0, 1.0);
        let (low, high) = (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]));
        let mut keep = 1.0f32;
        if low < 0.0 {
            keep = y / (y - low).max(1e-6);
        }
        if high > 1.0 {
            keep = keep.min((1.0 - y) / (high - y).max(1e-6));
        }
        c.map(|x| self.back.at((y + (x - y) * keep).max(0.0).sqrt()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_curves_meet_the_standards_numbers() {
        // BT.2408 table 1: 100 cd/m2 is 51 % of PQ, 203 is 58 %, 1000 is 75 %; HLG's 75 % is 203 cd/m2 of grey
        for (nits, v) in [(100.0, 0.508), (203.0, 0.581), (1000.0, 0.752), (10000.0, 1.0)] {
            assert!((pq(nits) - v).abs() < 0.001, "{nits}: {}", pq(nits));
            assert!((pq_light(pq(nits)) / nits - 1.0).abs() < 1e-6);
        }
        let e = hlg_scene(0.75);
        assert!((PEAK * e.powf(1.2) - 203.0).abs() < 1.0, "{}", PEAK * e.powf(1.2));
        assert!((hlg_scene(1.0) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn looked_up_colours_are_the_worked_out_ones() {
        // every colour of a coarse grid, and finer ones near black, against the formulas themselves
        let exact = |light: u8, v: [f64; 3]| -> [f64; 3] {
            let mut c = if light == 1 { v.map(pq_light) } else { v.map(hlg_scene) };
            if light == 2 {
                let y = (0.2627 * c[0] + 0.6780 * c[1] + 0.0593 * c[2]).max(1e-6).powf(0.2);
                c = c.map(|x| PEAK * y * x);
            }
            let most = c[0].max(c[1]).max(c[2]);
            let c = c.map(|x| x * bent(most) / most.max(1e-4) / WHITE);
            let c = [1.660491 * c[0] - 0.587641 * c[1] - 0.072850 * c[2], -0.124550 * c[0] + 1.1329 * c[1] - 0.008349 * c[2], -0.018151 * c[0] - 0.100579 * c[1] + 1.11873 * c[2]];
            let y = (0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]).clamp(0.0, 1.0);
            let (low, high) = (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]));
            let mut keep = 1.0f64;
            if low < 0.0 { keep = y / (y - low).max(1e-6); }
            if high > 1.0 { keep = keep.min((1.0 - y) / (high - y).max(1e-6)); }
            c.map(|x| (y + (x - y) * keep).clamp(0.0, 1.0).powf(1.0 / 2.4))
        };
        for light in [1, 2] {
            let s = Shown::new(light).unwrap();
            let mut worst = (0.0f64, [0.0; 3]);
            for scale in [1.0, 0.3, 0.1] {
                for i in 0..21 * 21 * 21 {
                    let v = [i % 21, i / 21 % 21, i / 441].map(|n| n as f64 / 20.0 * scale + 0.0013);
                    let (a, b) = (exact(light, v), s.show(v.map(|x| x as f32)));
                    let far = (0..3).map(|k| (a[k] - b[k] as f64).abs()).fold(0.0, f64::max);
                    if far > worst.0 { worst = (far, v); }
                }
            }
            println!("light {light}: at most {:.2} of 255 off, at {:?}", worst.0 * 255.0, worst.1);
            assert!(worst.0 * 255.0 < 1.0, "light {light}: {:.2} of 255 at {:?}", worst.0 * 255.0, worst.1);
        }
    }

    #[test]
    fn dim_light_is_kept_and_bright_light_bent_in_order() {
        assert_eq!(bent(50.0), 50.0);
        assert!((bent(PEAK) - WHITE).abs() < 0.1 && (bent(4000.0) - WHITE).abs() < 0.1);
        let all: Vec<f64> = (0..=1000).map(|n| bent(n as f64)).collect();
        assert!(all.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn greys_stay_grey_and_colours_in_range() {
        assert!(Shown::new(0).is_none());
        for light in [1, 2] {
            let s = Shown::new(light).unwrap();
            for i in 0..=20 {
                let v = i as f32 / 20.0;
                let g = s.show([v; 3]);
                assert!((g[0] - g[1]).abs() < 2e-3 && (g[1] - g[2]).abs() < 2e-3, "{light} {v}: {g:?}");
            }
            let w = s.show([1.0; 3]);
            assert!((w[0] - 1.0).abs() < 2e-3, "{w:?}");
            for c in [[0.7, 0.0, 0.0], [0.0, 0.7, 0.0], [0.0, 0.0, 0.7], [0.9, 0.2, 0.8]] {
                let o = s.show(c);
                assert!(o.iter().all(|v| (0.0..=1.0).contains(v)), "{o:?}");
            }
            // the same light as PQ and as HLG is shown the same
        }
        let (p, h) = (Shown::new(1).unwrap().show([pq(203.0) as f32; 3]), Shown::new(2).unwrap().show([0.75; 3]));
        assert!((p[0] - h[0]).abs() < 3e-3, "{p:?} {h:?}");
    }
}
