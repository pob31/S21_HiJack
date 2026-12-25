package com.pob31.s21monitor.osc

import com.pob31.s21monitor.osc.MonitorProtocol.Inbound
import org.junit.Assert.assertEquals
import org.junit.Test

class MonitorProtocolTest {

    /** Through the codec, as they arrive from the daemon. */
    @Test
    fun theProfileListsKeepTheirOrder() {
        fun parse(address: String) = MonitorProtocol.parse(
            OscCodec.decode(OscCodec.encode(address, listOf(OscInt(7), OscInt(2))))!!,
        )
        assertEquals(Inbound.Auxes(listOf(7, 2)), parse("/monitor/state/auxes"))
        assertEquals(Inbound.Inputs(listOf(7, 2)), parse("/monitor/state/inputs"))
    }
}
