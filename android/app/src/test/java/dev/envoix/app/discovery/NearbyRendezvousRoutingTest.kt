package dev.envoix.app.discovery

import dev.envoix.app.Settings
import dev.envoix.app.ffi.FfiNearbyInviteEndpoint
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class NearbyRendezvousRoutingTest {
    @Test
    fun `discovery filters are independent and only active in developer mode`() {
        val defaults = Settings(broker = "https://broker.example", relay = RELAY_URL, nearbyDisplayName = "Test device")
        val all = DiscoverySource.entries.toSet()
        assertEquals(all, defaults.enabledDiscoverySources())
        val debug = defaults.copy(devMode = true)
        assertEquals(all, debug.enabledDiscoverySources())
        assertEquals(all - DiscoverySource.Bluetooth, debug.copy(discoverBluetooth = false).enabledDiscoverySources())
        assertEquals(all - DiscoverySource.Mdns, debug.copy(discoverMdns = false).enabledDiscoverySources())
        val isolated = debug.copy(discoverBluetooth = false, discoverMdns = false)
        assertEquals(setOf(DiscoverySource.WifiAware), isolated.enabledDiscoverySources())
        assertEquals(all, isolated.copy(devMode = false).enabledDiscoverySources())
        assertEquals(all, defaults.copy(useRoom = false, useMdns = false).enabledDiscoverySources())
    }

    @Test
    fun `opening nearby with Bluetooth discovery off never checks runtime permissions`() {
        val defaults = Settings(broker = "https://broker.example", relay = RELAY_URL, nearbyDisplayName = "Test device")
        val lanOnly = defaults.copy(devMode = true, discoverBluetooth = false)
        assertFalse(lanOnly.needsBluetoothRequest { error("Bluetooth is disabled") })
        assertFalse(lanOnly.copy(discoverMdns = false).needsBluetoothRequest { error("Bluetooth is disabled") })
        assertTrue(lanOnly.copy(devMode = false).needsBluetoothRequest { false })
        assertTrue(defaults.needsBluetoothRequest { false })
        assertFalse(defaults.needsBluetoothRequest { true })
    }

    @Test
    fun `secure local-network inbox is preferred when both carriers are visible`() {
        assertEquals(
            DiscoverySource.Mdns,
            preferredRendezvousSource(
                selection(
                    sources = setOf(DiscoverySource.Bluetooth, DiscoverySource.Mdns),
                    route = route(relayUrl = RELAY_URL),
                ),
            ),
        )
    }

    @Test
    fun `bluetooth is selected only when no secure inbox capability was advertised`() {
        assertEquals(
            DiscoverySource.Bluetooth,
            preferredRendezvousSource(
                selection(
                    sources = setOf(DiscoverySource.Bluetooth, DiscoverySource.Mdns),
                    route = null,
                ),
            ),
        )
    }

    @Test
    fun `transfer invites stay on the carrier that supports them`() {
        assertEquals(
            DiscoverySource.Bluetooth,
            preferredRendezvousSource(
                selection(
                    sources = setOf(DiscoverySource.Bluetooth, DiscoverySource.Mdns),
                    route = route(directAddresses = listOf(DIRECT_ADDRESS)),
                ),
                roomInvitation = false,
            ),
        )
    }

    @Test
    fun `mdns presence without a valid inbox endpoint is discovery only`() {
        assertNull(
            preferredRendezvousSource(
                selection(
                    sources = setOf(DiscoverySource.Mdns),
                    route = null,
                ),
            ),
        )
    }

    @Test
    fun `room action is available only when an invitation carrier can deliver`() {
        assertFalse(
            canOfferNearbyRoom(
                selection(sources = setOf(DiscoverySource.Mdns), route = null),
            ),
        )
        assertTrue(
            canOfferNearbyRoom(
                selection(sources = setOf(DiscoverySource.Bluetooth), route = null),
            ),
        )
        assertTrue(
            canOfferNearbyRoom(
                selection(sources = setOf(DiscoverySource.Mdns), route = route(relayUrl = RELAY_URL)),
            ),
        )
    }

    @Test
    fun `public verification offers are admitted only from Bluetooth`() {
        val expires = System.currentTimeMillis() / 1_000L + 300
        val publicOffer = "envoix://ble/v1/123456?broker=example.test&expires=$expires"

        fun offer(source: DiscoverySource) =
            NearbyRendezvousOffer(
                "request",
                "0011223344556677",
                "Phone",
                publicOffer,
                source = source,
            )

        assertTrue(isSupportedIncomingRendezvousOffer(offer(DiscoverySource.Bluetooth)))
        assertFalse(isSupportedIncomingRendezvousOffer(offer(DiscoverySource.Mdns)))
        assertFalse(isSupportedIncomingRendezvousOffer(offer(DiscoverySource.WifiAware)))
        assertFalse(
            isSupportedIncomingRendezvousOffer(
                offer(DiscoverySource.Bluetooth).copy(
                    invite = "envoix://room/123456-a1b2-c3d4?broker=example.test",
                ),
            ),
        )
        assertFalse(
            isSupportedIncomingRendezvousOffer(
                offer(DiscoverySource.Bluetooth).copy(invite = "envoix://invite/v2/secret"),
            ),
        )
    }

    @Test
    fun `endpoint ids are normalized before typed core routing`() {
        assertEquals(
            ENDPOINT_ID,
            normalizeNearbyInboxEndpointId("  ${ENDPOINT_ID.uppercase()}  "),
        )
        assertNull(normalizeNearbyInboxEndpointId(ENDPOINT_ID.dropLast(1)))
        assertNull(normalizeNearbyInboxEndpointId("1" + ENDPOINT_ID.drop(1)))
    }

    @Test
    fun `typed core route round trip preserves the selected endpoint`() {
        val route =
            route(
                relayUrl = RELAY_URL,
                directAddresses = listOf(DIRECT_ADDRESS, "[2001:db8::1]:8443"),
            )

        val endpoint = route.toFfiNearbyInviteEndpoint()

        assertEquals(ENDPOINT_ID, endpoint.endpointId)
        assertEquals(RELAY_URL, endpoint.relayUrl)
        assertEquals(listOf(DIRECT_ADDRESS, "[2001:db8::1]:8443"), endpoint.directAddresses)
        assertEquals(route, endpoint.toNearbyInviteRoute())
    }

    @Test
    fun `typed core endpoint without a transport route is rejected`() {
        assertNull(
            FfiNearbyInviteEndpoint(
                endpointId = ENDPOINT_ID,
                relayUrl = null,
                directAddresses = emptyList(),
            ).toNearbyInviteRoute(),
        )
    }

    @Test
    fun `endpoint without relay or direct address is discovery only`() {
        assertNull(
            NearbyInviteRoute.normalized(
                endpointId = ENDPOINT_ID,
                relayUrl = null,
                directAddresses = emptyList(),
            ),
        )
    }

    @Test
    fun `bonjour TXT round trip preserves the exact bounded route`() {
        val route =
            route(
                relayUrl = RELAY_URL,
                directAddresses =
                    listOf(
                        DIRECT_ADDRESS,
                        "[2001:db8::1]:8443",
                    ),
            )

        val attributes = nearbyInviteTxtAttributes(route)
        val parsed = parseNearbyInviteTxtAttributes(attributes::get)

        assertEquals(
            mapOf(
                "ibox" to ENDPOINT_ID,
                "irelay" to RELAY_URL,
                "iaddr0" to DIRECT_ADDRESS,
                "iaddr1" to "[2001:db8::1]:8443",
            ),
            attributes,
        )
        assertEquals(route, parsed)
    }

    @Test
    fun `bonjour route rejects whitespace and caps addresses at four`() {
        val parsed =
            NearbyInviteRoute.normalized(
                endpointId = ENDPOINT_ID,
                relayUrl = "https://relay .example",
                directAddresses =
                    listOf(
                        "192.0.2.1:1",
                        "192.0.2.2:2",
                        "192.0.2.3:3",
                        "192.0.2.4:4",
                        "192.0.2.5:5",
                        "192.0.2.1:1",
                    ),
            )

        assertEquals(null, parsed?.relayUrl)
        assertEquals(
            listOf(
                "192.0.2.1:1",
                "192.0.2.2:2",
                "192.0.2.3:3",
                "192.0.2.4:4",
            ),
            parsed?.directAddresses,
        )
    }

    private fun selection(
        sources: Set<DiscoverySource>,
        route: NearbyInviteRoute?,
    ) = NearbyPairingSelection(
        discoveryPeerKey = "0011223344556677",
        displayName = "Nearby phone",
        sources = sources,
        nearbyInviteRoute = route,
    )

    private fun route(
        relayUrl: String? = null,
        directAddresses: List<String> = emptyList(),
    ) = NearbyInviteRoute.normalized(
        endpointId = ENDPOINT_ID,
        relayUrl = relayUrl,
        directAddresses = directAddresses,
    )!!

    private companion object {
        const val ENDPOINT_ID = "abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrst"
        const val RELAY_URL = "https://relay.example"
        const val DIRECT_ADDRESS = "192.0.2.44:8443"
    }
}
