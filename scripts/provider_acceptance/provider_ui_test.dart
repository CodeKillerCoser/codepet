// Staged into the Remote integration_test directory by the acceptance runner.
import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:codepet_remote/app/codepet_remote_app.dart';
import 'package:codepet_remote/application/conversations/conversation_timeline.dart';
import 'package:codepet_remote/application/ports/gateway_client.dart';
import 'package:codepet_remote/application/sync/gateway_event_window.dart';
import 'package:codepet_remote/features/conversations/widgets/conversation_timeline_view.dart';
import 'package:codepet_remote/application/ports/pairing_gateway.dart';
import 'package:codepet_remote/application/sessions/device_session.dart';
import 'package:codepet_remote/core/domain/models.dart';
import 'package:codepet_remote/devices/device_registry.dart';
import 'package:codepet_remote/features/conversations/conversation_detail_screen.dart';
import 'package:codepet_remote/features/home/remote_home_screen.dart';
import 'package:codepet_remote/pairing/pairing_service.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:path_provider/path_provider.dart';

part 'provider_stability.dart';

void main() {
  final binding = IntegrationTestWidgetsFlutterBinding.ensureInitialized();
  final checks = <String, String>{};
  var active = 'configuration';
  late Directory directory;
  late Map<String, dynamic> config;
  Map<String, dynamic> metadata = {};
  final result = binding.allTestsPassed.future.then((passed) async {
    final file = File('${directory.path}/result.tmp');
    await file.writeAsString(
      jsonEncode({
        'runId': config['runId'],
        'instance': config['instance'],
        'passed': passed,
        'stage': active,
        'checks': checks,
        ...metadata,
        'failures': binding.failureMethodsDetails
            .map((e) => e.details)
            .toList(),
      }),
    );
    await file.rename('${directory.path}/result.json');
  });
  unawaited(result);

  testWidgets('candidate provider completes the Remote conversation workflow', (
    tester,
  ) async {
    directory = await getApplicationDocumentsDirectory();
    config = jsonDecode(
      await File('${directory.parent.path}/files/provider-qa.json')
          .readAsString(),
    );
    final instance = config['instance'] as String;
    final runId = config['runId'] as String;
    final workspace = config['workspace'] as String;
    Finder keyed(String key) => find.byKey(Key(key));

    Future<void> until(bool Function() condition, String reason) async {
      final end = DateTime.now().add(const Duration(seconds: 50));
      while (!condition()) {
        if (DateTime.now().isAfter(end)) fail('$active: $reason');
        await tester.pump(const Duration(milliseconds: 150));
      }
    }

    Future<void> tap(Finder finder) async {
      await until(
        () => finder.evaluate().isNotEmpty,
        'Missing ${finder.description}',
      );
      await tester.ensureVisible(finder.first);
      await tester.pump(const Duration(milliseconds: 200));
      await tester.tap(finder.first);
      await tester.pump(const Duration(milliseconds: 350));
    }

    active = 'pair';
    final registry = DeviceRegistry(
      metadata: PreferencesMetadataStore(),
      credentials: const SecureCredentialStore(),
    );
    final clientId = await registry.loadOrCreateClientId();
    const pairing = LanPairingRequestGateway();
    var exchange = await pairing.create(
      candidate: PairingCandidate(
        deviceId: config['hostId'],
        displayName: 'Provider QA',
        host: '127.0.0.1',
        port: config['port'],
        tlsFingerprint: config['pin'],
        hostInitiated: false,
      ),
      clientId: clientId,
      clientDevice: DeviceDescriptor(
        deviceName: config['clientName'],
        operatingSystem: 'Android',
        systemVersion: 'emulator',
      ),
    );
    final deadline = DateTime.now().add(const Duration(seconds: 30));
    while (exchange.registration == null) {
      expect(exchange.attempt.state, PairingRequestState.pending);
      expect(
        DateTime.now().isBefore(deadline),
        isTrue,
        reason: 'pairing timed out',
      );
      await Future<void>.delayed(const Duration(milliseconds: 250));
      exchange = await pairing.status(
        attempt: exchange.attempt,
        clientId: clientId,
      );
    }
    final registration = exchange.registration!;
    await registry.register(registration.device, registration.credential);
    checks[active] = 'passed';

    Future<DeviceSession> openApp() async {
      await tester.pumpWidget(CodePetRemoteApp(registry: registry));
      await tap(keyed('provider-$instance'));
      final session = tester
          .widget<RemoteHomeScreen>(find.byType(RemoteHomeScreen))
          .sessions
          .single;
      await until(
        () =>
            session.selectedProvider?.id == instance &&
            session.selectedProvider!.isAvailable &&
            session.selectedProvider!.capabilitiesLoaded,
        'Provider not ready',
      );
      return session;
    }

    active = 'discover';
    var session = await openApp();
    final provider = session.selectedProvider!;
    expect(provider.pluginId, config['pluginId']);
    metadata = {
      'methods': provider.methods,
      'runtimeVersion': provider.runtimeVersion,
    };
    expect(provider.methods, containsAll(config['requiredMethods'] as List));
    checks[active] = 'passed';

    await binding.convertFlutterSurfaceToImage();
    Future<void> screenshot(String name) async {
      await tester.pump();
      await File('${directory.path}/$name.png')
          .writeAsBytes(await binding.takeScreenshot(name));
    }

    await screenshot('home');
    active = 'project-list';
    if (provider.methods.contains('project.list')) {
      await until(() {
        final state = session.providerData(instance, ProviderDataKind.projects);
        expect(
          state.status,
          isNot(ProviderDataStatus.failed),
          reason: state.error,
        );
        return state.status == ProviderDataStatus.ready;
      }, 'Project list did not load');
      checks[active] = 'passed';
    } else {
      checks[active] = 'unsupported';
    }
    active = 'project';
    final projectName = 'QA-$runId';
    final canCreateProject = provider.methods.contains('project.create');
    var folderKey = 'chat-project-card';
    if (canCreateProject) {
      await tap(keyed('project-create'));
      await tester.enterText(keyed('project-name'), projectName);
      await tester.enterText(keyed('project-roots'), workspace);
      await tap(keyed('confirm-project-save'));
      await until(
        () =>
            session.selectedProviderProjects.any((p) => p.name == projectName),
        'Created project missing',
      );
      final project = session.selectedProviderProjects.singleWhere(
        (p) => p.name == projectName,
      );
      expect(project.roots.map((r) => r.path), contains(workspace));
      folderKey = 'project-${project.key}';
      checks[active] = 'passed';
    } else {
      expect(keyed('project-create'), findsNothing);
      checks[active] = 'unsupported';
    }
    final screen = find.byType(ConversationDetailScreen);
    Future<ConversationSummary> createConversation() async {
      await tap(keyed(folderKey));
      await tap(keyed('project-new'));
      if (!canCreateProject)
        await tester.enterText(keyed('new-conversation-workspace'), workspace);
      final titleField = keyed('new-conversation-title');
      if (titleField.evaluate().isNotEmpty)
        await tester.enterText(titleField, projectName);
      await tap(keyed('confirm-new-conversation'));
      await until(
        () => screen.evaluate().isNotEmpty,
        'Conversation did not open',
      );
      final conversation = tester
          .widget<ConversationDetailScreen>(screen)
          .conversation;
      expect(conversation.providerId, instance);
      if (canCreateProject) {
        expect(
          conversation.project?.nativeResourceId,
          session.selectedProviderProjects
              .singleWhere((p) => p.name == projectName)
              .resource
              .nativeResourceId,
        );
      }
      return conversation;
    }

    active = 'create';
    var conversation = await createConversation();
    checks[active] = 'passed';

    bool assistantVisible(String marker) {
      final assistant = find.byWidgetPredicate(
        (w) =>
            w is ConversationTimelineBlockView &&
            w.block is AssistantMessageBlock &&
            (w.block as AssistantMessageBlock).text.contains(marker),
      );
      return find
          .descendant(
            of: assistant,
            matching: find.textContaining(marker, findRichText: true),
          )
          .evaluate()
          .isNotEmpty;
    }

    Future<void> revealReply(String marker) async {
      final timeline = keyed('conversation-detail');
      final deadline = DateTime.now().add(const Duration(seconds: 12));
      while (!assistantVisible(marker) && DateTime.now().isBefore(deadline)) {
        await tester.drag(timeline, const Offset(0, -320));
        await tester.pump(const Duration(milliseconds: 300));
      }
      expect(
        assistantVisible(marker),
        isTrue,
        reason:
            'Assistant output missing after scrolling to the newest message',
      );
    }

    Future<void> send(int turn, {String? action}) async {
      final marker = 'QA-$runId-$turn';
      final input = find.descendant(
        of: keyed('conversation-composer'),
        matching: find.byType(TextField),
      );
      await until(
        () =>
            input.evaluate().isNotEmpty &&
            tester.widget<TextField>(input).enabled == true,
        'Composer disabled',
      );
      final lease = session.runtimeLease!;
      final window = lease.openEventWindow();
      final turns = <String, TurnTask>{};
      final streamedItems = <String, Set<String>>{};
      final decisions = <ApprovalDecision>{};
      final cursor = window.startCursor ?? '';
      try {
        window.install(
          baselineCursor: cursor,
          snapshotCursor: cursor,
          onEvent: (observed) {
            final event = observed is ObservedGatewayEvent
                ? observed.event
                : observed;
            if (event is ApprovalChangedEvent &&
                event.conversationId == conversation.id &&
                event.approval.approvalDecision != null) {
              decisions.add(event.approval.approvalDecision!);
            }
            if (event is TurnUpsertedEvent &&
                event.turn.providerId == instance &&
                event.turn.conversationId == conversation.id) {
              turns[event.turn.id] = event.turn;
            }
            if (event is TurnOutputDeltaEvent &&
                event.providerId == instance &&
                event.conversationId == conversation.id &&
                event.delta.isNotEmpty) {
              streamedItems
                  .putIfAbsent(event.turnId, () => {})
                  .add(event.itemId);
            }
          },
        );
        await tester.enterText(
          input,
          action == null ? '请只回复 $marker' : 'CodePet-QA-$action $marker',
        );
        await tester.pump(const Duration(milliseconds: 200));
        await tap(find.byTooltip('发送'));
        if (action == 'approve' || action == 'deny') {
          await tap(keyed('approval-$action'));
          await until(
            () => decisions.contains(
              action == 'approve'
                  ? ApprovalDecision.approve
                  : ApprovalDecision.deny,
            ),
            'Missing approval decision event',
          );
        }
        if (action == 'interrupt') await tap(keyed('turn-interrupt'));
        if (action == 'interrupt' ||
            action == 'error' ||
            action == 'approve' ||
            action == 'deny') {
          await until(
            () => turns.values.any((t) => t.status.isTerminal),
            'Missing terminal event',
          );
          final terminal = turns.values.singleWhere((t) => t.status.isTerminal);
          if (action == 'interrupt')
            expect(
              terminal.status,
              TurnStatus.interrupted,
              reason: terminal.error?.message,
            );
          if (action == 'approve')
            expect(terminal.status, TurnStatus.completed);
          if (action == 'deny') {
            expect(
              terminal.status,
              isIn([TurnStatus.failed, TurnStatus.completed]),
            );
          }
          if (action == 'error') {
            expect(terminal.status, TurnStatus.failed);
            expect(terminal.error?.message, contains('QA quota exhausted'));
            await until(
              () => find
                  .textContaining('QA quota exhausted', findRichText: true)
                  .evaluate()
                  .isNotEmpty,
              'Missing failure reason in UI',
            );
          }
          expect(session.connectionState, DeviceConnectionState.online);
          checks[active] = 'passed';
          return;
        }
        await until(() {
          expect(
            turns.values.where((t) => t.status == TurnStatus.failed),
            isEmpty,
            reason: 'Provider reported failed turn',
          );
          return turns.values.any((t) => t.status == TurnStatus.completed);
        }, 'Completed turn event missing');
        // Native history can settle just after the final live event.
        final deadline = DateTime.now().add(const Duration(seconds: 10));
        GatewayMessage? persistedReply;
        do {
          final history = await lease.getConversation(conversation);
          final messages = history.detail.messages;
          for (final reply in messages.where(
            (m) =>
                m.role == MessageRole.assistant && m.content.contains(marker),
          )) {
            if (messages.any(
              (m) =>
                  m.role == MessageRole.user &&
                  m.turnId == reply.turnId &&
                  m.content.contains(marker),
            )) {
              persistedReply = reply;
              break;
            }
          }
          if (persistedReply != null) break;
          await tester.pump(const Duration(milliseconds: 500));
        } while (DateTime.now().isBefore(deadline));
        expect(
          persistedReply,
          isNotNull,
          reason: 'Completed turn is missing its matching user/assistant pair in reloaded history',
        );
        final reply = persistedReply!;
        // Some native stores reconstruct history turns from user-message IDs.
        // Link the live completion to persisted output by the assistant item.
        final completed = turns.values
            .where((t) => t.status == TurnStatus.completed)
            .single;
        final items = streamedItems[completed.id] ?? {};
        if (items.isNotEmpty) {
          expect(
            items,
            contains(reply.itemId ?? reply.id),
            reason: 'Live output missing from history',
          );
        }
        metadata['streamedTurn$turn'] = items.isNotEmpty;
        expect(tester.widget<TextField>(input).controller!.text, isEmpty);
        await revealReply(marker);
      } finally {
        await window.close();
      }
      checks[active] = 'passed';
    }

    active = 'send';
    await send(1);
    active = 'reconnect-history';
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pump(const Duration(milliseconds: 400));
    session = await openApp();
    if (provider.methods.contains('conversation.recent')) {
      await until(
        () => session.selectedProviderRecent?.supported == true,
        'Recent feed did not attach',
      );
      await tap(keyed('refresh-recent'));
      await until(
        () => session.selectedProviderRecentConversations.any(
          (c) => c.id == conversation.id,
        ),
        'Missing recent conversation',
      );
      checks['recent'] = 'passed';
    } else {
      checks['recent'] = 'unsupported';
      await tap(keyed(folderKey));
    }
    await tap(keyed('conversation-${conversation.id}'));
    await until(() => assistantVisible('QA-$runId-1'), 'History not restored');
    expect(
      tester.widget<ConversationDetailScreen>(screen).conversation.id,
      conversation.id,
    );
    checks[active] = 'passed';
    active = 'continue';
    await send(2);
    await screenshot('conversation');
    final failures = <String, String>{};
    final seconds = config['longTaskSeconds'] as int;
    Future<void> resetApp() async {
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump(const Duration(milliseconds: 400));
      session = await openApp();
    }

    Future<void> reopen() async {
      await resetApp();
      if (provider.methods.contains('conversation.recent')) {
        await tap(keyed('refresh-recent'));
      } else {
        await tap(keyed(folderKey));
      }
      await tap(keyed('conversation-${conversation.id}'));
      expect(
        tester.widget<ConversationDetailScreen>(screen).conversation.id,
        conversation.id,
      );
    }

    final stability = <String, dynamic>{};
    metadata['stability'] = stability;
    for (final kind in [
      if (provider.methods.contains('turn.steer')) 'steer',
      if (seconds > 0) 'long',
    ]) {
      for (var round = 1; round <= 2; round++) {
        active = '$kind-$round';
        final evidence = <String, dynamic>{};
        stability[active] = evidence;
        try {
          await resetApp();
          conversation = await createConversation();
          await exerciseStability(
            tester: tester,
            session: () => session,
            conversation: conversation,
            marker: 'QA-$runId-${kind == 'steer' ? 100 + round : 200 + round}',
            kind: kind,
            seconds: seconds,
            round: round,
            evidence: evidence,
            tap: tap,
            reopen: reopen,
            assistantVisible: assistantVisible,
          );
          await send(300 + (kind == 'steer' ? 0 : 10) + round);
          checks[active] = 'passed';
        } catch (error) {
          checks[active] = 'failed';
          failures[active] = error.toString();
          debugPrint('QA $active failed: $error');
          await screenshot('failed-$active');
        }
      }
    }
    if (config['exerciseControls'] == true) {
      await resetApp();
      conversation = await createConversation();
      var turn = 2;
      for (final action in ['approve', 'deny', 'interrupt', 'error']) {
        active = action;
        try {
          await send(++turn, action: action);
        } catch (error) {
          checks[active] = 'failed';
          failures[active] = error.toString();
          debugPrint('QA $active failed: $error');
          await screenshot('failed-$action');
        }
      }
      active = 'recover';
      try {
        await send(++turn);
      } catch (error) {
        checks[active] = 'failed';
        failures[active] = error.toString();
      }
    }
    if (failures.isNotEmpty) {
      active = failures.keys.first;
      metadata['caseErrors'] = failures;
      fail(failures.toString());
    }
    expect(tester.takeException(), isNull);
    active = 'complete';
    // The supervising runner enforces an overall deadline based on both timed tasks.
  }, timeout: Timeout.none);
}
