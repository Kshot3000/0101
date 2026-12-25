// RandomX with one addition: a signature is mixed into the working memory.

#include <cfenv>
#include <cstddef>
#include <cstdint>

#include "blake2/blake2.h"
#include "common.hpp"
#include "intrin_portable.h"
#include "virtual_machine.hpp"

// The same steps as randomx_calculate_hash in randomx.cpp, except for the
// marked one. The signature is the end of the message, and may be empty.
extern "C" void zero1_calculate_hash(randomx_vm *machine, const uint8_t *message,
		size_t messageSize, size_t signatureSize, void *output) {
#ifdef USE_CSR_INTRINSICS
	const unsigned int fpstate = _mm_getcsr();
#else
	fenv_t fpstate;
	fegetenv(&fpstate);
#endif

	alignas(16) uint64_t seed[8];
	blake2b(seed, sizeof(seed), message, messageSize, nullptr, 0);
	machine->initScratchpad(&seed);

	// The addition. The start of the scratchpad is read thousands of times by
	// every program, so nobody can compute the hash without the signature.
	// Otherwise a mining pool could keep its key to itself and send its workers
	// only the 64 bytes of the seed.
	uint8_t *scratchpad = static_cast<uint8_t *>(const_cast<void *>(machine->getScratchpad()));
	const uint8_t *signature = message + (messageSize - signatureSize);
	for (size_t i = 0; i < signatureSize; ++i) {
		scratchpad[i] ^= signature[i];
	}

	machine->resetRoundingMode();
	for (int chain = 0; chain < RANDOMX_PROGRAM_COUNT - 1; ++chain) {
		machine->run(&seed);
		blake2b(seed, sizeof(seed), machine->getRegisterFile(), sizeof(randomx::RegisterFile),
			nullptr, 0);
	}
	machine->run(&seed);
	machine->getFinalResult(output, RANDOMX_HASH_SIZE);

#ifdef USE_CSR_INTRINSICS
	_mm_setcsr(fpstate);
#else
	fesetenv(&fpstate);
#endif
}
