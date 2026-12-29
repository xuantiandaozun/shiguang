package com.shiguang.mobile.ui.pairing

import android.Manifest
import android.content.pm.PackageManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Key
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import com.shiguang.mobile.R
import com.shiguang.mobile.ui.AppStateViewModel
import kotlinx.coroutines.launch

@Composable
fun PairingScreen(appVm: AppStateViewModel) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    var mode by remember { mutableIntStateOf(0) } // 0 = 扫码/导入链接, 1 = 手动 Token
    var inviteInput by remember { mutableStateOf("") }
    var serverUrl by remember { mutableStateOf("http://") }
    var bootstrapToken by remember { mutableStateOf("") }
    var deviceName by remember { mutableStateOf(appVm.defaultDeviceName()) }

    var loading by remember { mutableStateOf(false) }
    var errorMsg by remember { mutableStateOf<String?>(null) }
    var showScanner by remember { mutableStateOf(false) }

    val cameraPermissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted ->
        if (granted) {
            showScanner = true
        } else {
            errorMsg = "未授予相机权限，可直接粘贴桌面端导入链接配对"
        }
    }

    fun startQrScan() {
        val granted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.CAMERA
        ) == PackageManager.PERMISSION_GRANTED
        if (granted) {
            showScanner = true
        } else {
            cameraPermissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }

    fun submitInvite(raw: String) {
        scope.launch {
            loading = true
            errorMsg = null
            appVm.pairWithInvite(raw, deviceName)
                .onFailure { errorMsg = it.message ?: "配对失败" }
            loading = false
        }
    }

    fun submitBootstrap() {
        scope.launch {
            loading = true
            errorMsg = null
            appVm.pairWithBootstrap(serverUrl, bootstrapToken, deviceName)
                .onFailure { errorMsg = it.message ?: "连接失败" }
            loading = false
        }
    }

    Scaffold { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp, vertical = 28.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp)
        ) {
            Spacer(modifier = Modifier.height(12.dp))
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp)
            ) {
                Image(
                    painter = painterResource(id = R.drawable.shiguang_logo),
                    contentDescription = "拾光 Logo",
                    contentScale = ContentScale.Crop,
                    modifier = Modifier
                        .size(54.dp)
                        .clip(RoundedCornerShape(16.dp))
                )
                Column {
                    Text(
                        text = "拾光 AI",
                        style = MaterialTheme.typography.headlineSmall,
                        fontWeight = FontWeight.Bold
                    )
                    Text(
                        text = "扫码绑定桌面端，随时选工作区对话排查",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                }
            }

            SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
                SegmentedButton(
                    selected = mode == 0,
                    onClick = { mode = 0; errorMsg = null },
                    shape = SegmentedButtonDefaults.itemShape(0, 2),
                    icon = { Icon(Icons.Default.QrCodeScanner, null, modifier = Modifier.size(18.dp)) }
                ) {
                    Text("扫码 / 导入链接")
                }
                SegmentedButton(
                    selected = mode == 1,
                    onClick = { mode = 1; errorMsg = null },
                    shape = SegmentedButtonDefaults.itemShape(1, 2),
                    icon = { Icon(Icons.Default.Key, null, modifier = Modifier.size(18.dp)) }
                ) {
                    Text("手动 Token")
                }
            }

            ElevatedCard(modifier = Modifier.fillMaxWidth()) {
                Column(
                    modifier = Modifier.padding(16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp)
                ) {
                    OutlinedTextField(
                        value = deviceName,
                        onValueChange = { deviceName = it },
                        label = { Text("本机名称（将在桌面端显示）") },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth()
                    )

                    if (mode == 0) {
                        Button(
                            onClick = { startQrScan() },
                            enabled = !loading,
                            modifier = Modifier.fillMaxWidth()
                        ) {
                            Icon(Icons.Default.QrCodeScanner, contentDescription = null)
                            Spacer(modifier = Modifier.width(8.dp))
                            Text("扫描桌面端一次性导入二维码")
                        }

                        HorizontalDivider()

                        OutlinedTextField(
                            value = inviteInput,
                            onValueChange = { inviteInput = it },
                            label = { Text("或粘贴一次性设备导入链接") },
                            placeholder = { Text("http://IP:18790/#invite=sginv_...") },
                            minLines = 2,
                            maxLines = 4,
                            modifier = Modifier.fillMaxWidth()
                        )

                        Button(
                            onClick = { submitInvite(inviteInput) },
                            enabled = !loading && inviteInput.isNotBlank(),
                            modifier = Modifier.fillMaxWidth()
                        ) {
                            if (loading) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(18.dp),
                                    strokeWidth = 2.dp
                                )
                                Spacer(modifier = Modifier.width(8.dp))
                            }
                            Text("一键配对登录")
                        }
                    } else {
                        OutlinedTextField(
                            value = serverUrl,
                            onValueChange = { serverUrl = it },
                            label = { Text("服务端地址") },
                            placeholder = { Text("http://192.168.1.10:18790") },
                            singleLine = true,
                            modifier = Modifier.fillMaxWidth()
                        )
                        OutlinedTextField(
                            value = bootstrapToken,
                            onValueChange = { bootstrapToken = it },
                            label = { Text("Bootstrap Token") },
                            visualTransformation = PasswordVisualTransformation(),
                            singleLine = true,
                            modifier = Modifier.fillMaxWidth()
                        )
                        Button(
                            onClick = { submitBootstrap() },
                            enabled = !loading && serverUrl.isNotBlank() && bootstrapToken.isNotBlank(),
                            modifier = Modifier.fillMaxWidth()
                        ) {
                            if (loading) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(18.dp),
                                    strokeWidth = 2.dp
                                )
                                Spacer(modifier = Modifier.width(8.dp))
                            }
                            Text("注册设备并连接")
                        }
                    }

                    if (!errorMsg.isNullOrBlank()) {
                        Surface(
                            color = MaterialTheme.colorScheme.errorContainer,
                            shape = RoundedCornerShape(10.dp),
                            modifier = Modifier.fillMaxWidth()
                        ) {
                            Text(
                                text = errorMsg!!,
                                color = MaterialTheme.colorScheme.onErrorContainer,
                                style = MaterialTheme.typography.bodySmall,
                                modifier = Modifier.padding(12.dp)
                            )
                        }
                    }
                }
            }

            Text(
                text = "安全说明：配对成功后，服务端颁发的 device_token 将使用 Android Keystore (AES-256-GCM) 加密保存于本机；你随时可以在桌面端单点吊销该设备权限。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
        }
    }

    if (showScanner) {
        QrScannerDialog(
            onResult = { text ->
                showScanner = false
                inviteInput = text
                submitInvite(text)
            },
            onDismiss = { showScanner = false }
        )
    }
}
