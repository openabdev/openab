#!/usr/bin/env perl

use strict;
use warnings;
use FindBin qw($Bin);
use File::Temp qw(tempfile);
use JSON::PP qw(encode_json);
use Test::More;

require "$Bin/review_contract.pl";

my $valid_body = <<'MARKDOWN';
# Summary

## Review Contract

### Goal
Ensure every PR declares a stable review boundary.

### Non-goals
This does not evaluate whether the proposed design is correct.

### Accepted Residual Risks
The validator checks structure only; maintainers review semantics.

### Acceptance Criteria
- [ ] All required sections contain meaningful content.
- [ ] Required headings appear once and in order.

### Follow-ups
None — semantic automation remains a maintainer decision.
MARKDOWN

is_deeply(
    [ReviewContract::validate_review_contract($valid_body)],
    [],
    'accepts a complete contract',
);

my $missing = $valid_body;
$missing =~ s/### Non-goals\n//;
ok(
    grep($_ eq 'Missing required heading: ### Non-goals',
        ReviewContract::validate_review_contract($missing)),
    'rejects a missing heading',
);

my $empty = $valid_body;
$empty =~ s/Ensure every PR declares a stable review boundary\./<!-- Add the goal. -->\n- [ ]/;
ok(
    grep($_ eq 'Section has no meaningful content: ### Goal',
        ReviewContract::validate_review_contract($empty)),
    'comments and empty checkboxes are not content',
);

my $placeholder = $valid_body;
$placeholder =~ s/This does not evaluate whether the proposed design is correct\./TBD/;
ok(
    grep($_ eq 'Section has no meaningful content: ### Non-goals',
        ReviewContract::validate_review_contract($placeholder)),
    'rejects placeholder-only content',
);

my $duplicate = $valid_body;
$duplicate =~ s/### Goal/### Goal\nUseful text.\n### Goal/;
ok(
    grep($_ eq 'Heading must appear exactly once: ### Goal',
        ReviewContract::validate_review_contract($duplicate)),
    'rejects duplicate headings',
);

my $wrong_order = $valid_body;
$wrong_order =~ s{### Goal\nEnsure every PR declares a stable review boundary\.\n\n### Non-goals\nThis does not evaluate whether the proposed design is correct\.}{### Non-goals\nThis does not evaluate whether the proposed design is correct.\n\n### Goal\nEnsure every PR declares a stable review boundary.};
is_deeply(
    [ReviewContract::validate_review_contract($wrong_order)],
    ['Review Contract headings must appear in the required order'],
    'rejects headings in the wrong order',
);

my $bare_none = $valid_body;
$bare_none =~ s/None — semantic automation remains a maintainer decision\./None/;
ok(
    grep($_ eq 'Section has no meaningful content: ### Follow-ups',
        ReviewContract::validate_review_contract($bare_none)),
    'bare None requires a reason',
);

my $todo_variant = $valid_body;
$todo_variant =~ s/The validator checks structure only; maintainers review semantics\./TODO: explain this later/;
ok(
    grep($_ eq 'Section has no meaningful content: ### Accepted Residual Risks',
        ReviewContract::validate_review_contract($todo_variant)),
    'rejects TODO placeholder variants',
);

my $fenced = "```markdown\n$valid_body```\n";
ok(
    grep($_ eq 'Missing required heading: ## Review Contract',
        ReviewContract::validate_review_contract($fenced)),
    'headings inside a fenced code block do not count',
);

my $commented = "<!--\n$valid_body-->\n";
ok(
    grep($_ eq 'Missing required heading: ## Review Contract',
        ReviewContract::validate_review_contract($commented)),
    'headings inside an HTML comment do not count',
);

my $leaked_follow_up = $valid_body;
$leaked_follow_up =~ s/None — semantic automation remains a maintainer decision\./## Validation\nUnrelated content must not satisfy Follow-ups./;
ok(
    grep($_ eq 'Section has no meaningful content: ### Follow-ups',
        ReviewContract::validate_review_contract($leaked_follow_up)),
    'content from the next peer heading cannot satisfy a section',
);

my $indented_heading = $valid_body;
$indented_heading =~ s/^## Review Contract/    ## Review Contract/m;
ok(
    grep($_ eq 'Missing required heading: ## Review Contract',
        ReviewContract::validate_review_contract($indented_heading)),
    'four-space-indented pseudo-headings do not count',
);

for my $empty_value ('None —', '[ ]', '1. [ ]') {
    my $empty_follow_up = $valid_body;
    $empty_follow_up =~ s/None — semantic automation remains a maintainer decision\./$empty_value/;
    ok(
        grep($_ eq 'Section has no meaningful content: ### Follow-ups',
            ReviewContract::validate_review_contract($empty_follow_up)),
        "rejects reasonless or empty Follow-ups: $empty_value",
    );
}

my ($body_handle, $body_path) = tempfile();
print {$body_handle} $valid_body;
close $body_handle;
is(
    system($^X, "$Bin/review_contract.pl", '--body-file', $body_path),
    0,
    'CLI succeeds for a valid contract',
);
open $body_handle, '>', $body_path or die "Cannot rewrite $body_path: $!";
print {$body_handle} "## Review Contract\n";
close $body_handle;
isnt(
    system($^X, "$Bin/review_contract.pl", '--body-file', $body_path),
    0,
    'CLI fails for an invalid contract',
);

my ($event_handle, $event_path) = tempfile();
print {$event_handle} encode_json({
    pull_request => {
        body => '',
        labels => [{name => 'review-contract-exempt'}],
    },
});
close $event_handle;
my ($event_body, $exempt, $exempt_reason) = ReviewContract::load_event($event_path);
is($event_body, '', 'loads an empty event body');
ok($exempt, 'recognizes the maintainer exemption label');
is($exempt_reason, 'label: review-contract-exempt', 'reports label exemption reason');
is(
    system($^X, "$Bin/review_contract.pl", '--event', $event_path),
    0,
    'CLI succeeds for label-exempt PR without a Review Contract',
);

my ($bot_event_handle, $bot_event_path) = tempfile();
print {$bot_event_handle} encode_json({
    pull_request => {
        body => 'Bump foo from 1.0.0 to 1.0.1',
        user => {login => 'dependabot[bot]'},
        labels => [],
    },
});
close $bot_event_handle;
my ($bot_body, $bot_exempt, $bot_reason) = ReviewContract::load_event($bot_event_path);
is($bot_body, 'Bump foo from 1.0.0 to 1.0.1', 'loads dependabot event body');
ok($bot_exempt, 'exempts dependabot[bot] pull requests');
is($bot_reason, 'bot author: dependabot[bot]', 'reports dependabot exemption reason');
open my $bot_cli, '-|', $^X, "$Bin/review_contract.pl", '--event', $bot_event_path
    or die "Cannot run review_contract.pl: $!";
my $bot_stdout = do { local $/; <$bot_cli> };
close $bot_cli;
is($?, 0, 'CLI succeeds for dependabot[bot] PR without a Review Contract');
like(
    $bot_stdout,
    qr/Review Contract validation exempted by bot author: dependabot\[bot\]/,
    'CLI stdout reports dependabot exemption reason',
);

my ($both_event_handle, $both_event_path) = tempfile();
print {$both_event_handle} encode_json({
    pull_request => {
        body => '',
        user => {login => 'dependabot[bot]'},
        labels => [{name => 'review-contract-exempt'}],
    },
});
close $both_event_handle;
my (undef, $both_exempt, $both_reason) = ReviewContract::load_event($both_event_path);
ok($both_exempt, 'exempts PR with both exempt label and dependabot[bot] author');
is(
    $both_reason,
    'label: review-contract-exempt',
    'label exemption takes precedence over bot author exemption',
);

my ($human_event_handle, $human_event_path) = tempfile();
print {$human_event_handle} encode_json({
    pull_request => {
        body => 'No contract here',
        user => {login => 'some-contributor'},
        labels => [],
    },
});
close $human_event_handle;
my (undef, $human_exempt, $human_reason) = ReviewContract::load_event($human_event_path);
ok(!$human_exempt, 'does not exempt regular contributor pull requests');
is($human_reason, '', 'returns empty exemption reason for regular contributor PRs');
isnt(
    system($^X, "$Bin/review_contract.pl", '--event', $human_event_path),
    0,
    'CLI fails for regular contributor PR without a Review Contract',
);

my @fail_closed_cases = (
    ['missing user', {body => '', labels => []}],
    ['non-hash user string', {body => '', user => 'dependabot[bot]', labels => []}],
    ['non-hash user array', {body => '', user => ['dependabot[bot]'], labels => []}],
    ['undef login', {body => '', user => {login => undef}, labels => []}],
    ['case-mismatch login Dependabot[bot]', {body => '', user => {login => 'Dependabot[bot]'}, labels => []}],
    ['trailing-space login "dependabot[bot] "', {body => '', user => {login => 'dependabot[bot] '}, labels => []}],
);
for my $case (@fail_closed_cases) {
    my ($name, $pr_payload) = @$case;
    my ($fh, $path) = tempfile();
    print {$fh} encode_json({pull_request => $pr_payload});
    close $fh;
    my (undef, $case_exempt, $case_reason) = ReviewContract::load_event($path);
    ok(!$case_exempt, "does not exempt fail-closed edge: $name");
    is($case_reason, '', "returns empty reason for fail-closed edge: $name");
}

done_testing();
