/* Runs PipeWire's biquad_set (spa/plugins/audioconvert/biquad.c) and prints
 * the normalised coefficients. Input on stdin: one case per line,
 * "<type> <freq Hz> <rate Hz> <Q> <gain dB>", type as in enum biquad_type.
 * Built by generate_reference_vectors.py against references/dsp/pipewire. */
#include <stdio.h>
#include "biquad.h"

int main(void) {
	int type;
	double freq, rate, q, gain;
	while (scanf("%d %lf %lf %lf %lf", &type, &freq, &rate, &q, &gain) == 5) {
		struct biquad bq;
		/* plugin_builtin.c: biquad_set(bq, type, freq * 2 / rate, Q, gain) */
		biquad_set(&bq, (enum biquad_type)type, freq * 2 / rate, q, gain);
		printf("{\"b\":[%.9g,%.9g,%.9g],\"a\":[%.9g,%.9g]}\n",
			(double)bq.b0, (double)bq.b1, (double)bq.b2, (double)bq.a1, (double)bq.a2);
	}
	return 0;
}
