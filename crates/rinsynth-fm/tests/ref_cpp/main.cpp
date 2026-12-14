// Minimal msfa reference renderer: replicates Dx7Note::init/compute
// (standard tuning, no MTS/MPE/portamento/controllers) on top of the raw
// msfa modules. Reads a packed 128-byte DX7 voice + renders N samples of
// the dexed-staged f32 output to a raw file.
//
//   usage: msfa_ref <packed128.bin> <note> <vel> <nsamples> <out.f32> [off_after]
//
// off_after: if >0, keyup() after that many samples (release test).

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <math.h>

#include "msfa/synth.h"
#include "msfa/env.h"
#include "msfa/pitchenv.h"
#include "msfa/lfo.h"
#include "msfa/freqlut.h"
#include "msfa/exp2.h"
#include "msfa/sin.h"
#include "msfa/fm_core.h"
#include "msfa/fm_op_kernel.h"

// ---- copied verbatim from dx7note.cc ----
const int FEEDBACK_BITDEPTH = 8;

const int32_t coarsemul[] = {
    -16777216, 0, 16777216, 26591258, 33554432, 38955489, 43368474, 47099600,
    50331648, 53182516, 55732705, 58039632, 60145690, 62083076, 63876816,
    65546747, 67108864, 68576247, 69959732, 71268397, 72509921, 73690858,
    74816848, 75892776, 76922906, 77910978, 78860292, 79773775, 80654032,
    81503396, 82323963, 83117622
};

int32_t midinote_to_logfreq(int midinote) {
    const int base = 50857777;
    const int step = (1 << 24) / 12;
    return base + step * midinote;
}

int32_t osc_freq(int midinote, int transpose, int mode, int coarse, int fine, int detune) {
    int32_t logfreq;
    if (mode == 0) {
        logfreq = midinote_to_logfreq(midinote + transpose);
        double detuneRatio = 0.0209 * exp(-0.396 * (((float)logfreq)/(1<<24))) / 7;
        logfreq += detuneRatio * logfreq * (detune - 7);
        logfreq += coarsemul[coarse & 31];
        if (fine) {
            logfreq += (int32_t)floor(24204406.323123 * log(1 + 0.01 * fine) + 0.5);
        }
    } else {
        logfreq = (4458616 * ((coarse & 3) * 100 + fine)) >> 3;
        logfreq += detune > 7 ? 13457 * (detune - 7) : 0;
    }
    return logfreq;
}

const uint8_t velocity_data[64] = {
    0, 70, 86, 97, 106, 114, 121, 126, 132, 138, 142, 148, 152, 156, 160, 163,
    166, 170, 173, 174, 178, 181, 184, 186, 189, 190, 194, 196, 198, 200, 202,
    205, 206, 209, 211, 214, 216, 218, 220, 222, 224, 225, 227, 229, 230, 232,
    233, 235, 237, 238, 240, 241, 242, 243, 244, 246, 246, 248, 249, 250, 251,
    252, 253, 254
};

int ScaleVelocity(int velocity, int sensitivity) {
    int clamped_vel = velocity < 0 ? 0 : velocity > 127 ? 127 : velocity;
    int vel_value = velocity_data[clamped_vel >> 1] - 239;
    return ((sensitivity * vel_value + 7) >> 3) << 4;
}

int ScaleRate(int midinote, int sensitivity) {
    int x = midinote / 3 - 7;
    if (x < 0) x = 0; if (x > 31) x = 31;
    return (sensitivity * x) >> 3;
}

const uint8_t exp_scale_data[] = {
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 14, 16, 19, 23, 27, 33, 39, 47, 56, 66,
    80, 94, 110, 126, 142, 158, 174, 190, 206, 222, 238, 250
};

int ScaleCurve(int group, int depth, int curve) {
    int scale;
    if (curve == 0 || curve == 3) {
        scale = (group * depth * 329) >> 12;
    } else {
        int raw_exp = exp_scale_data[group > 32 ? 32 : group];
        scale = (raw_exp * depth * 329) >> 15;
    }
    if (curve < 2) scale = -scale;
    return scale;
}

int ScaleLevel(int midinote, int break_pt, int left_depth, int right_depth,
               int left_curve, int right_curve) {
    int offset = midinote - break_pt - 17;
    if (offset >= 0) {
        return ScaleCurve((offset+1) / 3, right_depth, right_curve);
    } else {
        return ScaleCurve(-(offset-1) / 3, left_depth, left_curve);
    }
}

static const uint8_t pitchmodsenstab[] = {
    0, 10, 20, 33, 55, 92, 153, 255
};
static const uint32_t ampmodsenstab[] = {
    0, 4342338, 7171437, 16777216
};

// ---- minimal note: fields of Dx7Note minus tuning/MTS/porta ----
struct RefNote {
    Env env_[6];
    FmOpParams params_[6];
    PitchEnv pitchenv_;
    int32_t basepitch_[6];
    int32_t fb_buf_[2];
    int32_t fb_shift_;
    int32_t ampmodsens_[6];
    int opMode[6];
    uint8_t opSwitch_;
    int ampmoddepth_;
    int algorithm_;
    int pitchmoddepth_;
    int pitchmodsens_;
    int transpose_;

    void init(const uint8_t *packed128, int midinote, int velocity) {
        // expand packed128 → unpacked156
        uint8_t patch[156];
        memset(patch, 0, sizeof(patch));
        for (int op = 0; op < 6; op++) {
            int po = op * 17, uo = op * 21;
            for (int i = 0; i < 4; i++) {
                patch[uo + i] = packed128[po + i];
                patch[uo + 4 + i] = packed128[po + 4 + i];
            }
            patch[uo + 8] = packed128[po + 8];
            patch[uo + 9] = packed128[po + 9];
            patch[uo + 10] = packed128[po + 10];
            patch[uo + 11] = packed128[po + 11] & 3;
            patch[uo + 12] = (packed128[po + 11] >> 2) & 3;
            patch[uo + 13] = packed128[po + 12] & 7;
            patch[uo + 14] = packed128[po + 13] & 3;
            patch[uo + 15] = (packed128[po + 13] >> 2) & 7;
            patch[uo + 16] = packed128[po + 14];
            patch[uo + 17] = packed128[po + 15] & 1;
            patch[uo + 18] = (packed128[po + 15] >> 1) & 31;
            patch[uo + 19] = packed128[po + 16];
            patch[uo + 20] = (packed128[po + 12] >> 3) & 15;
        }
        for (int i = 0; i < 4; i++) {
            patch[126 + i] = packed128[102 + i];
            patch[130 + i] = packed128[106 + i];
        }
        patch[134] = packed128[110] & 31;
        patch[135] = packed128[111] & 7;
        patch[136] = packed128[111] & 8;
        patch[137] = packed128[112];
        patch[138] = packed128[113];
        patch[139] = packed128[114];
        patch[140] = packed128[115];
        patch[141] = packed128[116] & 0x10;
        patch[142] = packed128[116] & 7;
        patch[143] = (packed128[116] >> 5) & 7;
        patch[144] = packed128[117];
        for (int i = 0; i < 10; i++) patch[145 + i] = packed128[118 + i];
        patch[155] = 0x3f;

        // === Dx7Note::init ===
        int rates[4], levels[4];
        transpose_ = patch[144] - 24;
        for (int op = 0; op < 6; op++) {
            int off = op * 21;
            for (int i = 0; i < 4; i++) {
                rates[i] = patch[off + i];
                levels[i] = patch[off + 4 + i];
            }
            int outlevel = patch[off + 16];
            outlevel = Env::scaleoutlevel(outlevel);
            int level_scaling = ScaleLevel(midinote, patch[off + 8], patch[off + 9],
                                           patch[off + 10], patch[off + 11], patch[off + 12]);
            outlevel += level_scaling;
            outlevel = outlevel > 127 ? 127 : outlevel;
            outlevel = outlevel << 5;
            outlevel += ScaleVelocity(velocity, patch[off + 15]);
            outlevel = outlevel < 0 ? 0 : outlevel;
            int rate_scaling = ScaleRate(midinote, patch[off + 13]);
            env_[op].init(rates, levels, outlevel, rate_scaling);
            int mode = patch[off + 17];
            int coarse = patch[off + 18];
            int fine = patch[off + 19];
            int detune = patch[off + 20];
            int32_t freq = osc_freq(midinote, transpose_, mode, coarse, fine, detune);
            opMode[op] = mode;
            basepitch_[op] = freq;
            ampmodsens_[op] = ampmodsenstab[patch[off + 14] & 3];
            params_[op].phase = 0;
            params_[op].gain_out = 0;
        }
        for (int i = 0; i < 4; i++) {
            rates[i] = patch[126 + i];
            levels[i] = patch[130 + i];
        }
        pitchenv_.set(rates, levels);
        algorithm_ = patch[134];
        int feedback = patch[135];
        fb_shift_ = feedback != 0 ? FEEDBACK_BITDEPTH - feedback : 16;
        fb_buf_[0] = fb_buf_[1] = 0;
        pitchmoddepth_ = (patch[139] * 165) >> 6;
        pitchmodsens_ = pitchmodsenstab[patch[143] & 7];
        ampmoddepth_ = (patch[140] * 165) >> 6;
        opSwitch_ = patch[155];
    }

    // compute() with ctrls->pitch_mod=0, amp_mod=0, eg_mod=127, no porta,
    // pitch bend via pb_logfreq (Q24 logfreq units, engine passes it).
    void compute(int32_t *buf, int32_t lfo_val, int32_t lfo_delay,
                 int32_t pb_logfreq, FmCore *core) {
        uint32_t pmd = pitchmoddepth_ * lfo_delay;  // Q32
        int32_t senslfo = pitchmodsens_ * (lfo_val - (1 << 23));
        int32_t pmod_1 = (int32_t)((((int64_t) pmd) * (int64_t) senslfo) >> 39);
        pmod_1 = pmod_1 < 0 ? -pmod_1 : pmod_1;
        int32_t pitch_mod = pmod_1;
        pitch_mod = pitchenv_.getsample() + (pitch_mod * (senslfo < 0 ? -1 : 1));
        pitch_mod += pb_logfreq; // pitch_base = bend only

        lfo_val = (1<<24) - lfo_val;
        uint32_t amod_1 = (uint32_t)(((int64_t) ampmoddepth_ * (int64_t) lfo_delay) >> 8);
        amod_1 = (uint32_t)(((int64_t) amod_1 * (int64_t) lfo_val) >> 24);
        uint32_t amd_mod = amod_1; // eg_mod=127 → (1<<24)-(128<<17)=0

        for (int op = 0; op < 6; op++) {
            if (!(opSwitch_ & (1U << op))) {
                env_[op].getsample();
                params_[op].level_in = 0;
            } else {
                int32_t basepitch = basepitch_[op];
                if (opMode[op]) {
                    params_[op].freq = Freqlut::lookup(basepitch + pb_logfreq);
                } else {
                    params_[op].freq = Freqlut::lookup(basepitch + pitch_mod);
                }
                int32_t level = env_[op].getsample();
                if (ampmodsens_[op] != 0) {
                    uint32_t sensamp = (uint32_t)(((uint64_t) amd_mod) * ((uint64_t) ampmodsens_[op]) >> 24);
                    uint32_t pt = (uint32_t)exp(((float)sensamp)/262144 * 0.07 + 12.2);
                    uint32_t ldiff = (uint32_t)(((uint64_t)level) * (((uint64_t)pt<<4)) >> 28);
                    level -= ldiff;
                }
                params_[op].level_in = level;
            }
        }
        core->render(buf, params_, algorithm_, fb_buf_, fb_shift_);
    }

    void keyup() {
        for (int op = 0; op < 6; op++) env_[op].keydown(false);
        pitchenv_.keydown(false);
    }
};

int main(int argc, char **argv) {
    if (argc < 6) {
        fprintf(stderr, "usage: msfa_ref patch.bin note vel nsamples out.f32 [off_after]\n");
        return 2;
    }
    const char *patchpath = argv[1];
    int note = atoi(argv[2]);
    int vel = atoi(argv[3]);
    int nsamples = atoi(argv[4]);
    const char *outpath = argv[5];
    int off_after = argc > 6 ? atoi(argv[6]) : 0;

    FILE *f = fopen(patchpath, "rb");
    if (!f) { perror("patch"); return 2; }
    uint8_t packed[128];
    if (fread(packed, 1, 128, f) != 128) { fprintf(stderr, "short patch\n"); return 2; }
    fclose(f);

    Exp2::init();
    Tanh::init();
    Sin::init();
    Env::init_sr(44100.0);
    Freqlut::init(44100.0);
    Lfo::init(44100.0);
    PitchEnv::init(44100.0);

    FmCore core;
    Lfo lfo;
    // LFO params: unpacked patch[137..142] ↔ packed[112..116]:
    // speed=112, delay=113, [4]=key sync (116 bit4), [5]=wave (116 low3)
    uint8_t lfop[6] = { packed[112], packed[113], packed[114], packed[115],
                        (uint8_t)(packed[116] & 0x10), (uint8_t)(packed[116] & 7) };
    lfo.reset(lfop);
    lfo.keydown();

    RefNote n;
    n.init(packed, note, vel);

    FILE *o = fopen(outpath, "wb");
    int32_t buf[N];
    for (int done = 0; done < nsamples; done += N) {
        if (off_after > 0 && done == off_after) n.keyup();
        memset(buf, 0, sizeof(buf));
        int32_t lfovalue = lfo.getsample();
        int32_t lfodelay = lfo.getdelay();
        n.compute(buf, lfovalue, lfodelay, 0, &core);
        float out[N];
        for (int j = 0; j < N; j++) {
            int32_t val = buf[j] >> 4;
            int clip_val = val < -(1 << 24) ? 0x8000 : val >= (1 << 24) ? 0x7fff : val >> 9;
            out[j] = (float)clip_val / 32768.0f;
        }
        fwrite(out, sizeof(float), N, o);
    }
    fclose(o);
    return 0;
}
