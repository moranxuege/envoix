package dev.envoix.app.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.os.PersistableBundle
import android.text.format.DateFormat
import android.widget.Toast
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import dev.envoix.app.R
import java.util.Date

@OptIn(ExperimentalMaterial3Api::class, ExperimentalComposeUiApi::class)
@Composable
internal fun BrowserShareSheet(
    onExternalActivityChanged: (Boolean) -> Unit,
    onDismiss: () -> Unit,
) {
    val colors = Envoix.colors
    val scope = rememberCoroutineScope()
    val context = LocalContext.current
    val draft = remember { TransferDraftPreparationState(temporaryCache = context.cacheDir) }
    val sources = remember { TransferSourcePreparationCoordinator(context, scope).intents }
    val session = remember { BrowserShareSession(draft, scope) }
    val close = {
        session.stop()
        onDismiss()
    }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { session.stop() }
    DisposableEffect(session) {
        onDispose {
            session.stop()
            draft.discard()
        }
    }

    ModalBottomSheet(
        onDismissRequest = close,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = colors.surface,
    ) {
        Column(
            Modifier
                .fillMaxWidth()
                .semantics { testTagsAsResourceId = true }
                .testTag("browser_share_sheet")
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    appString(R.string.browser_share_title),
                    color = colors.text,
                    fontWeight = FontWeight.Bold,
                    fontSize = 18.sp,
                    modifier = Modifier.weight(1f),
                )
                TextButton(onClick = close) { Text(appString(R.string.common_done)) }
            }
            if (session.active) {
                BrowserShareLink(session)
            } else {
                TransferSourcePicker(
                    draft,
                    sources,
                    compressionPolicy = "never",
                    onExternalActivityChanged = onExternalActivityChanged,
                )
                val inventory = draft.summary.value?.inventory
                if (inventory?.fileCount == 0 && draft.preparedSources.isNotEmpty()) {
                    Text(appString(R.string.browser_share_empty), color = colors.muted)
                }
                BrowserShareSetup(session)
            }
        }
    }
}

@Composable
private fun BrowserShareSetup(session: BrowserShareSession) {
    val colors = Envoix.colors
    var addresses by remember { mutableStateOf(emptyList<String>()) }
    var address by remember { mutableStateOf("") }

    fun refresh() {
        addresses = session.addresses()
        if (address !in addresses) address = addresses.singleOrNull().orEmpty()
    }

    LifecycleEventEffect(Lifecycle.Event.ON_START) { refresh() }
    if (session.phase == BrowserSharePhase.Failed) {
        Text(appString(R.string.browser_share_failed), color = colors.danger)
    } else if (session.phase == BrowserSharePhase.Ended) {
        Text(appString(R.string.browser_share_ended), color = colors.muted)
    }
    Text(appString(R.string.browser_share_hint), color = colors.warning, fontSize = 14.sp)
    if (addresses.isEmpty()) {
        Text(appString(R.string.browser_share_offline), color = colors.muted)
    } else {
        Text(appString(R.string.browser_share_address), color = colors.text, fontWeight = FontWeight.SemiBold)
        addresses.forEach { candidate ->
            Row(
                Modifier
                    .fillMaxWidth()
                    .selectable(selected = candidate == address, role = Role.RadioButton) { address = candidate }
                    .padding(vertical = 8.dp),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                RadioButton(selected = candidate == address, onClick = null)
                Text(candidate, color = colors.text, fontFamily = FontFamily.Monospace)
            }
        }
    }
    TextButton(onClick = ::refresh) { Text(appString(R.string.browser_share_refresh)) }
    Button(
        onClick = { session.start(address) },
        enabled = session.ready && address.isNotBlank(),
        modifier = Modifier.fillMaxWidth().testTag("browser_share_start"),
    ) {
        Text(appString(R.string.browser_share_start))
    }
}

@Composable
private fun BrowserShareLink(session: BrowserShareSession) {
    val colors = Envoix.colors
    val context = LocalContext.current
    val copied = appString(R.string.activity_copied)
    Column(
        Modifier.fillMaxWidth(),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        when (session.phase) {
            BrowserSharePhase.Serving -> {
                val url = checkNotNull(session.link)
                Text(appString(R.string.browser_share_scan), color = colors.text)
                QrCode(url, 224.dp)
                Text(url, color = colors.text, fontFamily = FontFamily.Monospace, modifier = Modifier.testTag("browser_share_url"))
                OutlinedButton(
                    onClick = {
                        val clip = ClipData.newPlainText("Envoix", url)
                        clip.description.extras =
                            PersistableBundle().apply { putBoolean("android.content.extra.IS_SENSITIVE", true) }
                        context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(clip)
                        Toast.makeText(context, copied, Toast.LENGTH_SHORT).show()
                    },
                ) {
                    Text(appString(R.string.browser_share_copy))
                }
                val expiry = DateFormat.getTimeFormat(context).format(Date(session.expiresUnixMs))
                Text(appString(R.string.browser_share_expires, expiry), color = colors.text)
            }
            BrowserSharePhase.Draining -> Text(appString(R.string.browser_share_draining), color = colors.text)
            else -> CircularProgressIndicator()
        }
        Text(appString(R.string.browser_share_closing), color = colors.muted, fontSize = 13.sp)
        OutlinedButton(
            onClick = session::stop,
            modifier = Modifier.fillMaxWidth().testTag("browser_share_stop"),
        ) {
            Text(appString(R.string.browser_share_stop), color = colors.danger)
        }
    }
}
