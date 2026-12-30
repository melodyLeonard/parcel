import AppKit
import WebKit

@MainActor final class ParcelUI: NSObject, WKNavigationDelegate {
    private let view: WKWebView
    private var screens: [(size: NSSize, mobile: Bool, compact: Bool)] = [
        (.init(width: 980, height: 820), false, false),
        (.init(width: 820, height: 1180), true, false),
        (.init(width: 390, height: 844), true, true)
    ]

    override init() {
        let bridge = #"""
        const peers = [
          {id:'001122aa', name:'iPad', nearby:true},
          {id:'003344bb', name:'MacBook Air', nearby:false, saved:true}
        ];
        const snapshot = {
          id:'abcdef12', name:'Test Mac', default_name:'Test Mac', peers, transfers:[], packing:[],
          mobile:true, discovery:true, can_scan_qr:true, can_send_folder:true
        };
        const sent = [], decisions = [], opened = [], deleted = [], seeded = [], revoked = [], renamed = [];
        window.__TAURI__ = {core:{invoke:async (cmd, args) => {
          switch (cmd) {
            case 'snapshot': return structuredClone(snapshot);
            case 'invite_qr': return [[snapshot.name === snapshot.default_name,false],[false,true]];
            case 'rename_device':
              renamed.push(args.name);
              snapshot.name = args.name || snapshot.default_name;
              return snapshot.name;
            case 'scan_invite_qr': return 'test-invite';
            case 'preview_invite': return ['ffeeddcc','Test phone'];
            case 'open_file': return opened.push(args.id);
            case 'delete_received':
            case 'delete_folder': return deleted.push(args.id);
            case 'prepare_folder_delete': return 'request-' + args.id;
            case 'cancel_folder_delete': return revoked.push(args.token);
            case 'set_seeding': return seeded.push(args.id);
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
        view = WKWebView(frame: .zero, configuration: config)
        super.init()
        view.navigationDelegate = self
    }

    func run() {
        view.setFrameSize(screens[0].size)
        view.appearance = NSAppearance(named: screens[0].mobile ? .aqua : .darkAqua)
        let folder = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().appendingPathComponent("ui")
        view.loadFileURL(folder.appendingPathComponent("index.html"), allowingReadAccessTo: folder)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        let checks = #"""
        const el = selector => document.querySelector(selector);
        const check = (value, message) => { if (!value) throw Error(message); };
        const labeled = (selector, label) => {
          const button = el(selector);
          check(button?.offsetWidth && button.innerText.trim() === label, 'Missing visible label for ' + selector);
          return button;
        };
        const waitFor = async selector => {
          for (let i = 0; i < 120; i++) {
            if (el(selector)) return;
            await new Promise(resolve => setTimeout(resolve, 25));
          }
          throw Error('Missing ' + selector);
        };
        snapshot.mobile = mobile;
        snapshot.can_share = true;
        await waitFor('#pick-file:enabled');
        const theme = getComputedStyle(document.documentElement);
        const brightness = color => color.match(/\d+/g).slice(0, 3).reduce((sum, n) => sum + Number(n), 0);
        check((brightness(theme.color) < brightness(theme.backgroundColor)) === mobile,
              'Text and background did not follow system appearance');
        el('#pick-file').click();
        await waitFor('#compose:not([hidden])');
        check(el('#send-group').disabled, 'Sending allowed without recipients');
        for (const card of document.querySelectorAll('.send-file')) card.click();
        check(!sent.length && document.querySelectorAll('.send-file[aria-pressed=true]').length === 2,
              'Selecting devices must wait for Send');
        check(el('#send-group').innerText.trim() === '2', 'Missing selected recipient count');
        el('#send-group').click();
        el('#send-group').click();
        await waitFor('#compose[hidden]');
        check(sent.length === 1 && sent[0].token === 17 && sent[0].peers.join() === '001122aa,003344bb',
              'Expected one group send');

        el('#add').click();
        await waitFor('#qr:not([hidden])');
        const originalCode = el('#qr').toDataURL();
        const nameInput = el('#device-name');
        const enterName = name => {
          nameInput.value = name;
          nameInput.dispatchEvent(new Event('input', {bubbles:true}));
        };
        el('#rename-device').click();
        check(nameInput.offsetWidth && nameInput.value === snapshot.name, 'Missing current device name');
        enterName('Discarded name');
        el('#name-cancel').click();
        check(!renamed.length && !nameInput.offsetWidth && el('#name').textContent === snapshot.default_name,
              'Cancelling a rename changed the device name');
        el('#rename-device').click();
        check(nameInput.value === snapshot.default_name, 'Cancelled name was kept');
        enterName('📦'.repeat(24));
        check(!el('#name-save').disabled, 'A 96-byte name must be allowed');
        enterName('📦'.repeat(25));
        el('#name-save').click();
        check(!renamed.length && el('#name-save').disabled && nameInput.getAttribute('aria-invalid') === 'true',
              'A name over 96 UTF-8 bytes must be flagged before saving');
        const alias = 'Río Studio';
        enterName('  ' + alias + '  ');
        el('#name-save').click();
        await waitFor('#name-form[hidden]');
        await waitFor('#qr:not([hidden])');
        check(renamed.length === 1 && renamed[0] === alias && el('#name').textContent === alias &&
              el('#rename-device').innerText.includes(alias) && el('#identity').getAttribute('aria-label').includes(alias),
              'Saved name missing from the header or invite');
        check(el('#qr').toDataURL() !== originalCode, 'QR code still advertises the old name');
        el('#rename-device').click();
        check(nameInput.value === alias && el('#name-default').offsetWidth, 'Missing system name option');
        el('#name-default').click();
        check(nameInput.value === snapshot.default_name && renamed.length === 1, 'Reset must wait for Save');
        el('#name-save').click();
        await waitFor('#name-form[hidden]');
        await waitFor('#qr:not([hidden])');
        check(renamed.length === 2 && el('#name').textContent === snapshot.default_name &&
              el('#qr').toDataURL() === originalCode, 'Reset did not restore the default name and QR code');
        check(!el('#saved').open && !el('#saved').hidden, 'Expected collapsed saved devices');
        el('#saved summary').click();
        check(el('#saved[open]').innerText.includes('MacBook Air'), 'Missing saved device');
        el('#scan').click();
        await waitFor('#pair-confirm:not([hidden])');
        labeled('#pair-add', 'Add device');
        snapshot.transfers = [{
          id:42, peer:'iPad', peer_id:'001122aa', phase:'offered', incoming:true,
          file:'Lake.mov', size:20000000, bytes:0, group_size:2, route:'Apple direct TLS'
        }];
        await waitFor('#live article');
        check(!el('#receive').open && el('#pair-confirm strong').textContent === 'Test phone',
              'Incoming file interrupted pairing');
        labeled('#pair-back', 'Back').click();
        check(!el('#pair-start').hidden && el('#connect .close').offsetWidth, 'Back must return to the invite');
        el('#connect .close').click();
        await waitFor('#receive[open]');
        check(el('#offer-file strong').textContent === 'Lake.mov' && !el('#group-consent').hidden,
              'Missing file name or group consent');
        check(el('#sender').innerText.includes('Apple Direct') && el('#offer-file').innerText.includes('Downloads')
              && el('#accept').innerText === 'Accept' && el('#decline').innerText === 'Decline',
              'Missing connection, destination or decision labels');
        check(!decisions.length, 'Transfer accepted without confirmation');
        el('#decline').click();
        await waitFor('#receive:not([open])');
        check(decisions.length === 1 && decisions[0].id === 42 && decisions[0].accept === false,
              'Wrong transfer decision');

        Object.assign(peers[0], {name:'Bluebird', kind:'iphone'});
        snapshot.transfers = peers.map(({name, id}, i) => ({
          id: i + 1, file:'Sky.mov', peer:name, peer_id:id, phase:'transferring', can_pause:true,
          size:20000000, bytes:(i + 1) * 5000000, elapsed_ms:10000, route:i ? 'Relay QUIC' : 'Apple direct TLS'
        }));
        snapshot.transfers.push({...snapshot.transfers[0], id:3, file:'Map.pdf', phase:'complete', can_seed:true,
                                 incoming:true, saved_as:'/Downloads/Map.pdf'});
        snapshot.transfers.push({...snapshot.transfers[2], id:4, folder:true, file:'Trip.zip', saved_as:'/Downloads/Trip'});
        peers.push({id:'557788aa', name:'Pixel', nearby:true}, {id:'556699aa', name:'Studio PC', nearby:true});
        await waitFor('#history .can-open');
        const cards = [...document.querySelectorAll('#devices .device')];
        check(cards.length === 4 && new Set(cards.map(c => c.offsetTop)).size === (compact ? 2 : 1),
              'Unexpected device grid');
        const art = cards.map(card => card.querySelector('img.device-art'));
        await Promise.all(art.map(image => image.decode()));
        check(cards[0].innerText.includes('Bluebird') && /\/iphone(-dark)?\.svg$/.test(art[0].currentSrc),
              'Renamed active iPhone lost its device illustration');
        check(art.every(image => image.offsetWidth && image.offsetHeight) &&
              new Set(art.map(image => image.currentSrc)).size === cards.length, 'Missing device illustration');
        check(cards.filter(card => card.classList.contains('busy')).length === 2,
              'Only the two active recipients should be highlighted');
        check(document.documentElement.scrollWidth <= innerWidth, 'Layout overflows viewport');
        for (const [i, route] of ['Apple Direct', 'Internet relay'].entries()) {
          const row = el('#live [data-id="' + (i + 1) + '"]');
          const progress = (i + 1) * 25;
          check(row.innerText.includes(route) && row.innerText.includes('left') &&
                row.querySelector('progress').value === progress,
                'Wrong route or progress for ' + route);
          check(document.body.innerText.split(progress + '%').length === 2,
                'Missing or repeated progress for ' + route);
        }
        peers[0].name = 'Studio phone';
        await waitFor('#history .peer[aria-label="From Studio phone"]');
        check(el('#live [data-id="1"] .peer').innerText === 'Studio phone',
              'A transfer still shows the old name after discovery');
        el('#history [data-action=open_file]').click();
        check(opened.join() === '3', 'Tapping a received file did not open it');
        const more = [...document.querySelectorAll('#history .reveal-actions, #history [data-action=more]')]
          .find(button => button.offsetWidth && getComputedStyle(button).visibility === 'visible');
        check(more, 'File actions must be accessible without a swipe');
        more.click();
        check(el('#file-info').innerText.includes('Studio phone'), 'File details have a stale device name');
        el('#file-actions [data-action=seed]').click();
        await waitFor('#seed[open]');
        labeled('#seed-cancel', 'Cancel').click();
        check(!seeded.length && !el('#seed').open, 'Cancelled sharing must not start');
        const cancelDelete = async (label, name) => {
          await waitFor('#remove[open] #delete-file:enabled');
          check(el('#delete-item strong').innerText === name, 'Wrong item in deletion dialog');
          labeled('#delete-file', label);
          const closed = new Promise(resolve => el('#remove').addEventListener('close', resolve, {once:true}));
          labeled('#keep', 'Cancel').click();
          await closed;
          check(!deleted.length && !el('#remove').open, 'Cancelling ' + label + ' must keep the original');
        };
        more.click();
        await waitFor('#file-actions[open]');
        el('#file-actions [data-action=delete]').click();
        await cancelDelete('Delete file', 'Map.pdf');
        const reveal = el('#history .received-folder .reveal-actions');
        if (reveal.offsetWidth) reveal.click();
        el('#history .received-folder .trash').click();
        await cancelDelete('Delete folder', 'Trip');
        check(revoked.join() === 'request-4', 'Cancelled folder deletion must revoke its token');
        return true;
        """#
        let screen = screens.removeFirst()
        let args = ["compact": screen.compact, "mobile": screen.mobile]
        webView.callAsyncJavaScript(checks, arguments: args, in: nil, in: .page) { result in
            switch result {
            case .success where !self.screens.isEmpty: self.run()
            case .success: print("Desktop, tablet and phone transfer UI passed"); exit(0)
            case .failure(let error): print(screen.size, error as NSError); exit(1)
            }
        }
    }
}

MainActor.assumeIsolated {
    NSApplication.shared.setActivationPolicy(.prohibited)
    let test = ParcelUI()
    test.run()
    DispatchQueue.main.asyncAfter(deadline: .now() + 35) { exit(2) }
    NSApplication.shared.run()
}
