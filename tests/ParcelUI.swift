import AppKit
import WebKit

@MainActor final class ParcelUI: NSObject, WKNavigationDelegate {
    private let view: WKWebView

    override init() {
        let bridge = #"""
        const peers = [
          {id:'001122aa', name:'iPad', nearby:true},
          {id:'003344bb', name:'MacBook Air', nearby:false}
        ];
        const snapshot = {
          id:'abcdef12', name:'Test Mac', peers, transfers:[], packing:[],
          mobile:true, discovery:true, can_scan_qr:true, can_send_folder:true
        };
        const sent = [], decisions = [];
        window.__TAURI__ = {core:{invoke:async (cmd, args) => {
          switch (cmd) {
            case 'snapshot': return structuredClone(snapshot);
            case 'invite_qr': return [[true,false],[false,true]];
            case 'scan_invite_qr': return 'test-invite';
            case 'preview_invite': return ['ffeeddcc','Test phone'];
            case 'pick_for_group':
              snapshot.selection = {token:17, names:['Sky.mov'], folders:0, size:20000000};
              return true;
            case 'send_selection':
              sent.push(args);
              snapshot.selection = null;
              return true;
            case 'decide':
              decisions.push(args);
              snapshot.transfers = [];
              return true;
          }
        }}};
        """#
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.userContentController.addUserScript(WKUserScript(
            source: bridge, injectionTime: .atDocumentStart, forMainFrameOnly: true
        ))
        view = WKWebView(frame: NSRect(x: 0, y: 0, width: 820, height: 1180), configuration: config)
        super.init()
        view.navigationDelegate = self
    }

    func run() {
        let folder = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().appendingPathComponent("ui")
        view.loadFileURL(folder.appendingPathComponent("index.html"), allowingReadAccessTo: folder)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        let checks = #"""
        const el = selector => document.querySelector(selector);
        const check = (value, message) => { if (!value) throw Error(message); };
        const waitFor = async selector => {
          for (let i = 0; i < 120; i++) {
            if (el(selector)) return;
            await new Promise(resolve => setTimeout(resolve, 25));
          }
          throw Error('Missing ' + selector);
        };
        await waitFor('#pick-file:enabled');
        el('#pick-file').click();
        await waitFor('#compose:not([hidden])');
        check(el('#send-group').disabled, 'Sending allowed without recipients');
        for (const card of document.querySelectorAll('.send-file')) card.click();
        check(!sent.length && document.querySelectorAll('.send-file[aria-pressed=true]').length === 2,
              'Selecting devices must wait for Send');
        el('#send-group').click();
        el('#send-group').click();
        await waitFor('#compose[hidden]');
        check(sent.length === 1 && sent[0].token === 17 && sent[0].peers.join() === '001122aa,003344bb',
              'Expected one group send');

        el('#add').click();
        await waitFor('#qr:not([hidden])');
        el('#scan').click();
        await waitFor('#pair-confirm:not([hidden])');
        snapshot.transfers = [{
          id:42, peer:'iPad', peer_id:'001122aa', phase:'offered', incoming:true,
          file:'Lake.mov', size:20000000, bytes:0, group_size:2
        }];
        await waitFor('#live article');
        check(!el('#receive').open && el('#pair-confirm strong').textContent === 'Test phone',
              'Incoming file interrupted pairing');
        el('#connect .close').click();
        await waitFor('#receive[open]');
        check(el('#offer-file strong').textContent === 'Lake.mov' && !el('#group-consent').hidden,
              'Missing file name or group consent');
        check(!decisions.length, 'Transfer accepted without confirmation');
        el('#decline').click();
        await waitFor('#receive:not([open])');
        check(decisions.length === 1 && decisions[0].id === 42 && decisions[0].accept === false,
              'Wrong transfer decision');
        return true;
        """#
        webView.callAsyncJavaScript(checks, arguments: [:], in: nil, in: .page) { result in
            switch result {
            case .success: print("Group send, pairing and incoming transfer passed"); exit(0)
            case .failure(let error): print(error as NSError); exit(1)
            }
        }
    }
}

MainActor.assumeIsolated {
    NSApplication.shared.setActivationPolicy(.prohibited)
    let test = ParcelUI()
    test.run()
    DispatchQueue.main.asyncAfter(deadline: .now() + 20) { exit(2) }
    NSApplication.shared.run()
}
