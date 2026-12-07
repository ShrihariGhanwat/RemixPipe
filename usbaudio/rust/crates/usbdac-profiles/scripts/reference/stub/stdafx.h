// Stand-ins for the Windows-only pieces Equalizer APO's filter sources include.
// Only used to compile the reference harness; never part of usbdac.
#pragma once
#include <cfloat>
#include <cmath>
#include <cstdlib>
#include <cwchar>
#define __forceinline inline
#define __declspec(x)
#define swscanf_s swscanf
