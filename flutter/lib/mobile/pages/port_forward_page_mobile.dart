import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';

/// Mobile port-forward / SOCKS5 tunnel page (M7, v3 273).
///
/// Mirrors the desktop page's logic (desktop/pages/port_forward_page.dart):
/// Forward mode maps a local port to (host, port) on the controlled side;
/// SOCKS5 mode opens a local dynamic SOCKS5 front end (remote_port = -1
/// sentinel, credentials via peer options). The green banner reflects the
/// real listener state via `pf_state` events (`ffiModel.pfListeningPorts`).
class PortForwardPageMobile extends StatefulWidget {
  const PortForwardPageMobile({
    Key? key,
    required this.id,
    required this.password,
    this.loginMethod = '',
    this.forceRelay,
    this.isSharedPassword,
    this.connToken,
  }) : super(key: key);
  final String id;
  final String? password;
  final String loginMethod;
  final bool? forceRelay;
  final bool? isSharedPassword;
  final String? connToken;

  @override
  State<PortForwardPageMobile> createState() => _PortForwardPageMobileState();
}

class _PortForwardPageMobileState extends State<PortForwardPageMobile> {
  final TextEditingController localPortController = TextEditingController();
  final TextEditingController remoteHostController = TextEditingController();
  final TextEditingController remotePortController = TextEditingController();
  final TextEditingController socksUserController = TextEditingController();
  final TextEditingController socksPassController = TextEditingController();
  var isSocksMode = false;
  RxList<_PortForward> pfs = RxList.empty(growable: true);
  late FFI _ffi;

  @override
  void initState() {
    super.initState();
    _ffi = FFI(null);
    _ffi.start(widget.id,
        isPortForward: true,
        password: widget.password,
        loginMethod: widget.loginMethod,
        isSharedPassword: widget.isSharedPassword,
        forceRelay: widget.forceRelay,
        connToken: widget.connToken);
    debugPrint("Mobile port forward page init success with id ${widget.id}");
  }

  @override
  void dispose() {
    localPortController.dispose();
    remoteHostController.dispose();
    remotePortController.dispose();
    socksUserController.dispose();
    socksPassController.dispose();
    _ffi.close();
    _ffi.dialogManager.dismissAll();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      backgroundColor: Theme.of(context).scaffoldBackgroundColor,
      appBar: AppBar(
        centerTitle: true,
        title: Text(translate('TCP tunneling')),
        leading: IconButton(
          onPressed: () => Navigator.pop(context),
          icon: const Icon(Icons.close),
        ),
      ),
      body: SafeArea(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            buildPrompt(context),
            Expanded(child: buildTunnelList(context)),
          ],
        ),
      ),
    );
  }

  Widget buildPrompt(BuildContext context) {
    return Obx(() {
      // Real listener state (pf_state events, v3 273): the green banner shows
      // only when the configured local ports are actually bound. A bind
      // failure surfaces as an error dialog and the banner stays hidden.
      final listening = _ffi.ffiModel.pfListeningPorts;
      final show =
          pfs.isNotEmpty && pfs.every((pf) => listening.contains(pf.localPort));
      return Offstage(
        offstage: !show,
        child: Container(
          height: 45,
          color: const Color(0xFF007F00),
          child: Column(
            mainAxisAlignment: MainAxisAlignment.center,
            children: [
              Text(
                translate('Listening ...'),
                style: const TextStyle(fontSize: 16, color: Colors.white),
              ),
              Text(
                translate('not_close_tcp_tip'),
                style: const TextStyle(
                    fontSize: 10, color: Color(0xFFDDDDDD), height: 1.2),
              )
            ],
          ),
        ),
      );
    });
  }

  Widget buildTunnelList(BuildContext context) {
    return Obx(() => ListView.builder(
          itemCount: pfs.length + 2,
          itemBuilder: (context, index) {
            if (index == 0) {
              return buildModeRow(context);
            } else if (index == 1) {
              return buildAddRow(context);
            } else {
              return buildDataRow(context, pfs[index - 2], index - 2);
            }
          },
        ));
  }

  Widget buildModeRow(BuildContext context) {
    return Container(
      height: 44,
      color: Theme.of(context).scaffoldBackgroundColor,
      child: Row(children: [
        Text(translate('Mode'),
                style:
                    const TextStyle(fontSize: 14, fontWeight: FontWeight.bold))
            .marginOnly(left: 12),
        const SizedBox(width: 12),
        GestureDetector(
          onTap: () => setState(() => isSocksMode = false),
          child: Row(children: [
            Icon(isSocksMode
                ? Icons.radio_button_off
                : Icons.radio_button_on,
                size: 18),
            const SizedBox(width: 4),
            Text(translate('Forward')),
          ]),
        ),
        const SizedBox(width: 16),
        GestureDetector(
          onTap: () => setState(() => isSocksMode = true),
          child: Row(children: [
            Icon(isSocksMode
                ? Icons.radio_button_on
                : Icons.radio_button_off,
                size: 18),
            const SizedBox(width: 4),
            Text(translate('SOCKS5')),
          ]),
        ),
      ]),
    );
  }

  Widget buildAddRow(BuildContext context) {
    var portInputFormatter = [
      FilteringTextInputFormatter.allow(RegExp(
          r'^([0-9]|[1-9]\d|[1-9]\d{2}|[1-9]\d{3}|[1-5]\d{4}|6[0-4]\d{3}|65[0-4]\d{2}|655[0-2]\d|6553[0-5])$'))
    ];

    InputDecoration decoration(String? hint) => InputDecoration(
          isDense: true,
          hintText: hint,
          border: const OutlineInputBorder(),
        );

    Widget input(TextEditingController controller,
            {List<TextInputFormatter>? inputFormatters, String? hint}) =>
        Expanded(
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 6),
            child: TextField(
              controller: controller,
              inputFormatters: inputFormatters,
              decoration: decoration(hint),
            ),
          ),
        );

    return Container(
      padding: const EdgeInsets.symmetric(vertical: 8),
      decoration:
          BoxDecoration(color: Theme.of(context).colorScheme.background),
      child: Row(children: [
        input(localPortController,
            inputFormatters: portInputFormatter,
            hint: translate('Local Port')),
        const Icon(Icons.arrow_forward_sharp, size: 18),
        if (isSocksMode)
          input(socksUserController, hint: translate('Username (optional)'))
        else
          input(remoteHostController, hint: 'localhost'),
        if (isSocksMode)
          input(socksPassController, hint: translate('Password (optional)'))
        else
          input(remotePortController,
              inputFormatters: portInputFormatter,
              hint: translate('Remote Port')),
        ElevatedButton(
          onPressed: () async {
            int? localPort = int.tryParse(localPortController.text);
            if (localPort == null) return;
            if (isSocksMode) {
              await bind.mainSetPeerOption(
                  id: widget.id,
                  key: 'socks5_user',
                  value: socksUserController.text.trim());
              await bind.mainSetPeerOption(
                  id: widget.id,
                  key: 'socks5_pass',
                  value: socksPassController.text);
              await bind.sessionAddPortForward(
                  sessionId: _ffi.sessionId,
                  localPort: localPort,
                  remoteHost: '',
                  remotePort: -1);
              localPortController.clear();
              socksUserController.clear();
              socksPassController.clear();
            } else {
              int? remotePort = int.tryParse(remotePortController.text);
              if (remotePort != null) {
                await bind.sessionAddPortForward(
                    sessionId: _ffi.sessionId,
                    localPort: localPort,
                    remoteHost: remoteHostController.text.trim().isEmpty
                        ? 'localhost'
                        : remoteHostController.text.trim(),
                    remotePort: remotePort);
                localPortController.clear();
                remoteHostController.clear();
                remotePortController.clear();
              }
            }
            refreshTunnelConfig();
          },
          child: Text(translate('Add')),
        ).marginSymmetric(horizontal: 8),
      ]),
    );
  }

  Widget buildDataRow(BuildContext context, _PortForward pf, int index) {
    Widget cell(String label) => Expanded(
          child: Text(label,
                  style: const TextStyle(fontSize: 16))
              .marginOnly(left: 12),
        );

    return Container(
      height: 52,
      decoration: BoxDecoration(
          color: index % 2 == 0
              ? MyTheme.currentThemeMode() == ThemeMode.dark
                  ? const Color(0xFF202020)
                  : const Color(0xFFF4F5F6)
              : Theme.of(context).colorScheme.background),
      child: Row(children: [
        cell(pf.localPort.toString()),
        const SizedBox(width: 8),
        const Icon(Icons.arrow_forward_sharp, size: 16),
        const SizedBox(width: 8),
        if (pf.isSocks) cell(translate('SOCKS5')) else cell(pf.remoteHost),
        if (pf.isSocks) cell(translate('SOCKS5')) else cell(pf.remotePort.toString()),
        IconButton(
          icon: const Icon(Icons.close),
          onPressed: () async {
            await bind.sessionRemovePortForward(
                sessionId: _ffi.sessionId, localPort: pf.localPort);
            refreshTunnelConfig();
          },
        ),
      ]),
    );
  }

  void refreshTunnelConfig() async {
    String peer = bind.mainGetPeerSync(id: widget.id);
    Map<String, dynamic> config = jsonDecode(peer);
    List<dynamic> infos = config['port_forwards'] as List;
    List<_PortForward> result = List.empty(growable: true);
    for (var e in infos) {
      result.add(_PortForward.fromJson(e));
    }
    pfs.value = result;
  }
}

class _PortForward {
  int localPort;
  String remoteHost;
  int remotePort;

  _PortForward.fromJson(List<dynamic> json)
      : localPort = json[0] as int,
        remoteHost = json[1] as String,
        remotePort = json[2] as int;

  /// v3 273: remotePort -1 is the SOCKS5 sentinel.
  bool get isSocks => remotePort == -1;
}
