package dev.passage.profiles

/** Explicit opt-in profile for the Player's selected PCM chain. */
public class PlayerPcmProfileBinding(profile: PassageProfile) {
    private val lock = Any()
    private var canonical = PassageProfiles.profileFromJson(profile.toJson())
    private var revision = 0L
    private var active: ProfileOutput? = null
    private var bypassed = false

    /** Builds the replacement processor on the caller's thread before its next write. */
    public fun update(profile: PassageProfile): Unit = synchronized(lock) {
        val frozen = PassageProfiles.profileFromJson(profile.toJson())
        check(!bypassed || !frozen.enabled) { "A disabled profile requires a new output before it can be enabled" }
        active?.updateProfile(frozen)
        canonical = frozen
        revision = Math.addExact(revision, 1L)
    }

    public fun generation(): Long = synchronized(lock) { revision }
    public fun currentOutput(): ProfileOutput? = synchronized(lock) { active }

    internal fun open(target: dev.usbdac.PcmOutput, format: dev.usbdac.WriteFormat,
        transport: kotlinx.coroutines.flow.StateFlow<dev.usbdac.BitPerfectState>): ProfileOutput? = synchronized(lock) {
        check(active == null && !bypassed) { "A profile output is already active" }
        if (!canonical.enabled) { bypassed = true; null }
        else PassageProfiles.wrap(target, format, canonical, transport).also { active = it }
    }
    internal fun retired(output: ProfileOutput) = synchronized(lock) { if (active === output) active = null }
    internal fun retiredBypass() = synchronized(lock) { bypassed = false }
}
