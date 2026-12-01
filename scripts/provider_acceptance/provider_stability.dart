part of 'provider_acceptance_test.dart';

Future<void> exerciseStability({
  required WidgetTester tester,
  required DeviceSession Function() session,
  required ConversationSummary conversation,
  required String marker,
  required String kind,
  required int seconds,
  required int round,
  required Map<String, dynamic> evidence,
  required Future<void> Function(Finder) tap,
  required Future<void> Function() reopen,
  required bool Function(String) assistantVisible,
}) async {
  final clock = Stopwatch()..start();
  final milestones = <String, int>{};
  evidence['conversationId'] = conversation.id;
  evidence['elapsedMs'] = milestones;
  void mark(String step) {
    milestones[step] = clock.elapsedMilliseconds;
    debugPrint('QA $marker $step ${milestones[step]} ms');
  }

  final arrivals = <String, int>{};
  evidence['arrivalMs'] = arrivals;
  var reconnected = false;
  final turnStates = <String, TurnStatus>{};
  final output = <String, String>{};
  final itemTurns = <String, String>{};
  final original = kind == 'long'
      ? 'CodePet-QA-long $seconds $marker'
      : 'CodePet-QA-steer $marker';
  final guideMarker = '${marker}9';
  final guides = [
    if (round == 2) 'CodePet-QA-guide ${marker}8',
    'CodePet-QA-guide $guideMarker',
  ];
  final first = '${kind == 'long' ? 'START' : 'OPEN'}-$marker';
  final last = kind == 'long' ? 'END-$marker' : 'ACK-$guideMarker';
  evidence['observedTurns'] = <String, String>{};
  GatewayEventWindow watch() {
    final w = session().runtimeLease!.openEventWindow();
    final cursor = w.startCursor ?? '';
    w.install(
      baselineCursor: cursor,
      snapshotCursor: cursor,
      onEvent: (observed) {
        final event = observed is ObservedGatewayEvent
            ? observed.event
            : observed;
        if (event is TurnUpsertedEvent &&
            event.turn.conversationId == conversation.id &&
            event.turn.providerId == conversation.providerId) {
          turnStates[event.turn.id] = event.turn.status;
          evidence['observedTurns'][event.turn.id] = event.turn.status.name;
        }
        if (event is TurnOutputDeltaEvent &&
            event.conversationId == conversation.id &&
            event.providerId == conversation.providerId) {
          output.update(
            event.turnId,
            (s) => s + event.delta,
            ifAbsent: () => event.delta,
          );
          final text = output[event.turnId]!;
          for (final entry in {
            'first': first,
            'mid': 'MID-$marker',
            'last': last,
          }.entries) {
            if (text.contains(entry.value) &&
                !arrivals.containsKey(entry.key)) {
              arrivals[entry.key] = clock.elapsedMilliseconds;
              if (entry.key == 'last')
                evidence['lastAfterReconnect'] = reconnected;
            }
          }
        }
        if (event is ConversationItemUpsertedEvent &&
            event.conversationId == conversation.id) {
          final item = event.item;
          if (item != null &&
              item.role == MessageRole.user &&
              guides.contains(item.content.trim())) {
            itemTurns[item.itemId ?? item.id] = item.turnId;
          }
        }
      },
    );
    return w;
  }

  Future<void> waitFor(
    bool Function() condition,
    String step, {
    int timeout = 40,
  }) async {
    final deadline = clock.elapsed + Duration(seconds: timeout);
    while (!condition()) {
      expect(
        clock.elapsed < deadline,
        isTrue,
        reason: 'Timed out at $step. Evidence: $evidence',
      );
      expect(session().connectionState, DeviceConnectionState.online);
      expect(
        turnStates.values.where(
          (s) => s == TurnStatus.failed || s == TurnStatus.interrupted,
        ),
        isEmpty,
      );
      await tester.pump(const Duration(milliseconds: 150));
    }
    mark(step);
  }

  final input = find.descendant(
    of: find.byKey(const Key('conversation-composer')),
    matching: find.byType(TextField),
  );
  Future<void> submit(String text, String tooltip) async {
    await waitFor(
      () =>
          input.evaluate().isNotEmpty &&
          tester.widget<TextField>(input).enabled == true,
      'composer-$tooltip',
    );
    await tester.enterText(input, text);
    await tester.pump(const Duration(milliseconds: 200));
    await tap(find.byTooltip(tooltip));
  }

  var window = watch();
  try {
    await submit(original, '发送');
    await waitFor(() => output.values.any((s) => s.contains(first)), 'first');
    final id = output.keys.single;
    evidence['turnId'] = id;
    if (kind == 'steer') {
      final queue = session().runtimeLease!.inputQueue!;
      for (final guide in guides) {
        await submit(guide, '加入队列');
        await waitFor(() => find.text(guide).evaluate().isNotEmpty, 'queued');
        final pending = await queue.getInputQueue(conversation);
        final row = pending.items.singleWhere((item) => item.text == guide);
        await tap(find.byKey(ValueKey('queue-menu-${row.id}')));
        final action = find.byKey(ValueKey('queue-steer-${row.id}'));
        expect(tester.widget<PopupMenuItem<String>>(action).enabled, isTrue);
        await tap(action);
        await waitFor(
          () => find.byKey(ValueKey('queue-item-${row.id}')).evaluate().isEmpty,
          'steer-accepted-${row.sequence}',
        );
      }
      await waitFor(() => itemTurns.length >= guides.length, 'guide-received');
      expect(itemTurns.values, everyElement(id));
      expect(itemTurns, hasLength(guides.length));
      evidence['deliveredGuides'] = itemTurns.length;
      expect((await queue.getInputQueue(conversation)).items, isEmpty);
      mark('queue-drained');
    } else {
      await waitFor(
        () => output[id]!.contains('MID-$marker'),
        'mid',
        timeout: seconds ~/ 2 + 40,
      );
      await window.close();
      await reopen();
      reconnected = true;
      window = watch();
      final detail = (await session().runtimeLease!.getConversation(
        conversation,
      )).detail;
      expect(
        detail.activeTurn?.id,
        id,
        reason: 'Same active turn after reconnect',
      );
      mark('reconnected');
      await waitFor(
        () =>
            output[id]!.contains('RESUMED-$marker') &&
            assistantVisible('RESUMED-$marker'),
        'resumed-visible',
        timeout: seconds ~/ 4 + 35,
      );
      expect(turnStates[id]?.isTerminal, isFalse);
    }
    await waitFor(
      () => (output[id] ?? '').contains(last),
      'last',
      timeout: kind == 'long' ? seconds ~/ 2 + 40 : 45,
    );
    await waitFor(() => turnStates[id] == TurnStatus.completed, 'completed');
    expect(turnStates.keys.toSet(), {
      id,
    }, reason: 'All live events belong to the original turn');
    if (kind == 'long') {
      expect(evidence['lastAfterReconnect'], isTrue);
      expect(
        arrivals['last']! - arrivals['first']!,
        greaterThanOrEqualTo(seconds * 1000 - 2000),
      );
    }
    final completeReply = kind == 'long'
        ? '$first MID-$marker RESUMED-$marker $last'
        : last;
    await waitFor(() => assistantVisible(completeReply), 'visible');
    await window.close();
    await reopen();
    await waitFor(() => assistantVisible(completeReply), 'restored');
    final lease = session().runtimeLease!;
    var page = await lease.getConversation(conversation);
    final messages = [...page.detail.messages];
    final cursors = <String>{};
    while (page.nextCursor != null) {
      final cursor = page.nextCursor!;
      expect(cursors.add(cursor), isTrue, reason: 'Repeated history cursor');
      expect(
        cursors.length,
        lessThan(10),
        reason: 'Unexpected history length in a fresh QA session',
      );
      page = await lease.getConversationPage(conversation, cursor: cursor);
      messages.addAll(page.detail.messages);
    }
    expect(
      messages.where(
        (m) => m.role == MessageRole.user && m.content.trim() == original,
      ),
      hasLength(1),
    );
    if (kind == 'steer') {
      for (final guide in guides) {
        expect(
          messages.where(
            (m) => m.role == MessageRole.user && m.content.trim() == guide,
          ),
          hasLength(1),
        );
      }
      expect(
        (await session().runtimeLease!.inputQueue!.getInputQueue(conversation))
            .items,
        isEmpty,
      );
    }
    final replies = messages.where(
      (m) => m.role == MessageRole.assistant && m.content.contains(last),
    );
    final reply = replies.single.content;
    final tokens = kind == 'long'
        ? [first, 'MID-$marker', 'RESUMED-$marker', last]
        : [last];
    var previous = -1;
    for (final token in tokens) {
      expect(token.allMatches(reply), hasLength(1));
      expect(reply.indexOf(token), greaterThan(previous));
      previous = reply.indexOf(token);
    }
    mark('history');
  } finally {
    await window.close();
  }
}
