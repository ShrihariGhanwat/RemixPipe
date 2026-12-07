#pragma once
#include <string>
// Equalizer APO's replaceCharacters: every character of `from` becomes `to`
// (an empty `to` removes it).
class StringHelper {
public:
	static std::wstring replaceCharacters(const std::wstring& s, const std::wstring& from, const std::wstring& to) {
		std::wstring result;
		for (wchar_t c : s) {
			if (from.find(c) != std::wstring::npos)
				result += to;
			else
				result += c;
		}
		return result;
	}
	static std::wstring trim(const std::wstring& s) {
		size_t start = s.find_first_not_of(L" \t");
		if (start == std::wstring::npos) return L"";
		size_t end = s.find_last_not_of(L" \t");
		return s.substr(start, end - start + 1);
	}
};
