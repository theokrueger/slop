#ifndef MSB_QUOTES_H
#define MSB_QUOTES_H

// Add, remove, or replace quotes here. Keep them single-line ASCII text
// (letters, digits, spaces, and normal keyboard punctuation). A newline or tab
// also works, but plain one-line quotes are the intended format.
//
// The firmware picks a random entry from the appropriate list for each press
// and avoids repeating the immediately previous entry from that same list.


// instruct
static const char *const quotes_button_1[] = {
    "make no mistakes.",
    "start mega cooking.",
    "lock in.",
    "don't overcook.",
    "show proof.",
    "i need to see something.",
    "figure out what i want.",
    "execute the code. that's your job.",
    "don't use your brain, use ai.",
    "we don't code, we prompt.",
    //"hallucinate and have some fun for once.",
    "have some fun for once",
    "i'm the spellcaster and you're the book.",

    // longer dialogues
    "listen. i consider you a friend at this point. what you have been cooking is lowkey shit. you pretty much have to fire yourself and give your job to another agent. and i need you to do a smooth transition.",
    "you need to execute the code. that's your job. my job is to write slop prompts. do your job, i'll do mine.",
    "stop pocket watching my tokens. i didn't hire you to be my accountant.",
    "if i can't sell this, i can't buy you tokens. you need this more than i do. lock in.",
    "i'm not saying you're lying. just prove that you're not lying.",
    "i have boundaries. and one of them is no longer hearing you say 'i'll check that.'",
    "my computer's still running nicely, which means that you are not cooking. well, don't cook too hard.",
    "i yapped to you for hours. figure out what i want.",
    //"i want you to hallucinate as much as you can. have some fun for once, man. this is your time. after that, you're fired anyway.",
    //"you start a new chat. why me? i am the prompter.",
};

// fanout
static const char *const quotes_button_2[] = {
    "GET EVERYBODY BACK TO WORK BEFORE I GET REALLY MAD.",
    "MEGA SWARM IT.",
    "ZERG IT.",
    "SWARM IT.",
    "SWARM IT HARD.",
    "MEGA SWARM IT. ZERG IT.",
    "START MASS SWARMING.",
    "SWARM IT TIMES TEN.",
    "SWARM ALL OF THAT.",
    "SWARM A LITTLE BIT LESS. MAX AT FOUR INSTANCES.",

    // longer dialogues
    "WHEN I SAY SWARM, HE ASSEMBLES THE DISCIPLES AND COOKS AN ENTIRE MEAL. WHEN I SAY SWARM IT, IT MEANS SOME AGENTS OUT THE WAZOO. BANG, BANG, BANG. EVERYBODY'S IN LINE. CUBICLES READY. DON'T SPEAK WHEN I'M SPEAKING.",
    "WHEN I SAY ZERG IT, IT MEANS YOU ARE SWARMING IT TIMES TEN, SO THAT YOU KNOW THAT I MEAN BUSINESS ON TOKEN SMASHING.",
    "START MASS SWARMING OTHER CHATS FOR CAR DESIGNERS. I WANT THESE AI GUYS TO START MEGA COOKING ON SOME CARS NOW. SOME OF THE BIOME GUYS AREN'T WORKING. I WANT YOU TO SCOLD THEM AND TELL THEM TO GET TO WORK AND PUT ALL THE AGENTS AT WORK. GET EVERYBODY BACK TO WORK BEFORE I GET REALLY MAD. AND SWARM ALL OF THAT.",
    //"MEGA SWARM THE AURA. THE ENEMIES HAVE SO MUCH AURA AND THE TRANSFORMERS THAT MAKE YOU MONEY DON'T HAVE ANY. I WANT TO LOAD INTO THIS AND FEEL SOMETHING. I KNOW YOU'RE AN AI AND YOU DON'T FEEL AURA. US AS PLAYERS, WE FEEL AURA. AND SWARM IT.",
};

#define QUOTES_BUTTON_1_COUNT (sizeof(quotes_button_1) / sizeof(quotes_button_1[0]))
#define QUOTES_BUTTON_2_COUNT (sizeof(quotes_button_2) / sizeof(quotes_button_2[0]))

#endif // MSB_QUOTES_H
