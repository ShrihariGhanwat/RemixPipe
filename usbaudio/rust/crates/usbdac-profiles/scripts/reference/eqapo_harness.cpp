// Runs Equalizer APO's own filter factory and biquad code on configuration
// lines and prints what it builds, as JSON lines. Input on stdin: one case per
// line, "<sample rate>\t<configuration line>".
//
// Built by generate_reference_vectors.py against references/dsp/equalizer-apo.
// Standard headers first, so the access override below only reaches the
// Equalizer APO classes.
#include <cstdio>
#include <iostream>
#include <regex>
#include <sstream>
#include <string>
#include <unordered_map>
#include <vector>
#define private public
#define protected public
#include "BiQuadFilterFactory.h"
#include "BiQuadFilter.h"
#include "PreampFilterFactory.h"
#include "PreampFilter.h"
#include "helpers/StringHelper.h"
#undef private
#undef protected

static std::wstring widen(const std::string& s) { return std::wstring(s.begin(), s.end()); }

int main() {
	std::string input;
	BiQuadFilterFactory biquads;
	PreampFilterFactory preamps;
	while (std::getline(std::cin, input)) {
		size_t tab = input.find('\t');
		if (tab == std::string::npos) continue;
		double rate = std::stod(input.substr(0, tab));
		std::wstring line = widen(input.substr(tab + 1));
		// FilterEngine::loadConfigFile: split at the first ':' and trim the key.
		size_t pos = line.find(L':');
		std::printf("{\"rate\":%.17g,", rate);
		if (pos == std::wstring::npos) { std::printf("\"kind\":\"none\"}\n"); continue; }
		std::wstring key = StringHelper::trim(line.substr(0, pos));
		std::wstring value = line.substr(pos + 1);
		std::wstring valueCopy = value;
		std::vector<IFilter*> made = preamps.createFilter(L"", key, valueCopy);
		if (!made.empty()) {
			PreampFilter* preamp = static_cast<PreampFilter*>(made[0]);
			std::printf("\"kind\":\"preamp\",\"gain\":%.9g}\n", (double)preamp->gain);
			continue;
		}
		valueCopy = value;
		made = biquads.createFilter(L"", key, valueCopy);
		if (made.empty()) { std::printf("\"kind\":\"none\"}\n"); continue; }
		BiQuadFilter* filter = static_cast<BiQuadFilter*>(made[0]);
		filter->initialize((float)rate, 0, std::vector<std::wstring>{L"L"});
		BiQuad& bq = filter->biquads[0];
		std::printf("\"kind\":\"biquad\",\"type\":%d,\"freq\":%.17g,\"gain\":%.17g,\"width\":%.17g,"
			"\"isBandwidthOrS\":%s,\"isCornerFreq\":%s,\"b\":[%.17g,%.17g,%.17g],\"a\":[%.17g,%.17g]}\n",
			(int)filter->type, filter->freq, filter->dbGain, filter->bandwidthOrQOrS,
			filter->isBandwidthOrS ? "true" : "false", filter->isCornerFreq ? "true" : "false",
			bq.a0, bq.a[0], bq.a[1], bq.a[2], bq.a[3]);
	}
	return 0;
}
