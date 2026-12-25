package com.pob31.s21monitor.model

/** Connection details for a monitoring profile (the native/UDP path is
 *  name-only — PINs are web-only). Persisted via CredentialsStore. */
data class Credentials(
    val name: String,
    val host: String,
    val port: Int,
)

/** One input→aux send the musician can control. dB level, −1..+1 pan, on/off. */
data class SendState(
    val input: Int,
    val aux: Int,
    val level: Float = OFF_DB,
    val pan: Float = 0f,
    val on: Boolean = false,
    val name: String = "",
)

/** One aux master strip. */
data class AuxState(
    val aux: Int,
    val fader: Float = OFF_DB,
    val mute: Boolean = false,
    val name: String = "",
)

/** Why the link to the daemon isn't up, when it isn't (audit A7). */
enum class LinkProblem {
    /** Nothing has come back from the daemon's address since the link began. */
    NO_REPLY,
    /** The daemon replied that it has no monitor profile by this name. */
    UNKNOWN_NAME,
    /** The daemon was answering, and has stopped. */
    LOST,
    /** The daemon answers but doesn't reach the desk, or is in offline mode. */
    NO_DESK,
    /** Nothing from the daemon's address, but monitor replies came from
     *  another one ([MonitorUiState.replyFrom]): the daemon has several
     *  addresses and answers from a different one. */
    OTHER_ADDRESS,
    /** Android stopped the link (a foreground-service time limit). */
    STOPPED,
}

/** Immutable snapshot the UI renders. Replaced wholesale on each change so
 *  Compose recomposes from a single StateFlow. */
data class MonitorUiState(
    /** The daemon is answering, knows this profile and reaches the desk;
     *  controls are live. */
    val connected: Boolean = false,
    val problem: LinkProblem? = null,
    /** Where stray monitor replies came from, for [LinkProblem.OTHER_ADDRESS]. */
    val replyFrom: String? = null,
    val console: String = "",
    val sends: Map<Pair<Int, Int>, SendState> = emptyMap(), // key = (input, aux)
    val auxes: Map<Int, AuxState> = emptyMap(),
    /** The profile's auxes and inputs in the operator's order. Anything else
     *  in [sends] and [auxes] has been taken out of the profile and isn't
     *  shown. `null` with an older daemon, which doesn't send them. */
    val auxOrder: List<Int>? = null,
    val inputOrder: List<Int>? = null,
) {
    /** Auxes this client controls: in the profile's order, or else the union
     *  of strip + send auxes, sorted. */
    val availableAuxes: List<Int>
        get() = auxOrder ?: (auxes.keys + sends.keys.map { it.second }).distinct().sorted()

    fun sendsForAux(aux: Int): List<SendState> =
        inputOrder?.mapNotNull { sends[it to aux] }
            ?: sends.values.filter { it.aux == aux }.sortedBy { it.input }

    /** This state with another client's echoed change applied to the send
     *  (input, aux). An echo for a send this client doesn't already have is
     *  ignored: it would add a strip for an input this musician can't see,
     *  in among their own strips (audit A1). */
    fun withSendEcho(input: Int, aux: Int, transform: (SendState) -> SendState): MonitorUiState {
        val key = input to aux
        val send = sends[key] ?: return this
        return copy(sends = sends + (key to transform(send)))
    }
}

/** Inaudible floor / "off" sentinel, matching the daemon + Flutter client. */
const val OFF_DB = -150f
