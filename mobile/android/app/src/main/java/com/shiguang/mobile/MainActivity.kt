package com.shiguang.mobile

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.lifecycle.viewmodel.compose.viewModel
import com.shiguang.mobile.ui.AppStateViewModel
import com.shiguang.mobile.ui.MainShell
import com.shiguang.mobile.ui.pairing.PairingScreen
import com.shiguang.mobile.ui.theme.ShiguangTheme

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            ShiguangTheme {
                val appVm: AppStateViewModel = viewModel()
                val session by appVm.session.collectAsState()
                if (session.credentials == null || session.api == null) {
                    PairingScreen(appVm = appVm)
                } else {
                    MainShell(appVm = appVm, session = session)
                }
            }
        }
    }
}
